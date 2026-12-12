# Why did rex convert a video?

Open Download Logs in the server's Troubleshooting page. In `Plex Media Server.log`, find `PLAYBACK decision` near the time of the request. Match its short `session` tag to `PLAYBACK start` for the conversion request. The tag is derived from the account, session and item. Clients that supply no session handle can reuse a tag across plays, so check the timestamp too.

- `requestedMedia` and `requestedPart` are the indexes supplied by the app. `mediaIndex`, `mediaId` and `partId` identify the selection rex evaluated. Indexes start at zero. The app chooses a version. Its reason for picking that version is unknown.
- `audio` and `subtitle` identify the tracks used in the decision. A null value means no selection was available to report. `maxSize`, `maxKbps` and `serverMaxKbps` separate the client's size and bitrate limits from the server limit.
- `profileFormatsForContainer` lists up to eight video and audio combinations from the profile for that container. Each list shows up to 16 recognized codecs. A null list means the row has no explicit restriction for that field. Other profile rules, including subtitle and track selection, still apply.
- `why` explains the direct play decision. `decision` gives the result or proposed conversion. A start line shows which pipeline the client requested next. Remux keeps the original codecs, audio conversion changes the audio, and video transcode re-encodes the video. Check `audioCopy` and `subtitles` for simultaneous changes. Burning subtitles draws them into the picture. A start request alone cannot prove a frame reached the screen.
- `otherDirectPlayVersions` lists other single-part copies that pass the server profile and known limits with their own selected tracks. An empty list means no other version qualified. Null means rex could not make that comparison, for example when the app makes its own direct play decision or disabled direct play.

When sharing a report, copy just the relevant PLAYBACK lines. Other logs can include library names or network details.
