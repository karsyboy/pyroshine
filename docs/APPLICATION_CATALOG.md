# Application catalog

How Pyroshine discovers applications, keeps their IDs stable and offers them
to clients. User-facing scanner settings are in the
[configuration reference](CONFIGURATION.md#application_scanner) and the
[Applications page](MANAGEMENT.md#applications). Paths are relative to
`moonshine-core/src/`.

## Ownership

`app_scanner/` owns what clients are offered. The `library` thread runs every
scanner, follows their metadata and publishes immutable `CatalogSnapshot`s
through a `watch` channel; `/applist`, `/appasset` and `/launch` clone the
snapshot current when the request starts, and `/launch` copies the chosen
entry's `ApplicationConfig` into the `SessionContext`. The catalog is therefore
never consulted by a running session: a refresh cannot stop, restart or
reconfigure it, and `/serverinfo` keeps reporting the launched ID. The worker
never takes session-manager locks.

```text
launcher metadata ──inotify / periodic fingerprint──► library thread
  (manifests, pga.db,                                  scan changed sources (units)
   library JSON, .desktop)                             reconcile + identities + visibility
                                                       ──watch──► CatalogSnapshot (Arc)
                                                                   ├─ webserver: applist, appasset, launch
                                                                   └─ management: library page and its events
```

A client with a [profile](PROFILES.md) is offered a list of its own, which the same thread makes
from the profile's files when the client asks. The published snapshot does not change by that.
See [what a client is offered](PROFILES.md#what-a-client-is-offered).

## Units and failures

A scanner reports results per unit (a Steam library
folder, the installation's user shortcuts, a Heroic library file, a desktop-entry
directory, the Lutris database, the Epic Games Launcher's `installations.jsonl`, the Bottles
Library, the Faugus `games.json`).
A unit that cannot be read keeps its previous entries, marked stale, for up to
seven days; a source that cannot list its units keeps all of them; a single
unreadable Steam manifest keeps that game. Units are dropped only when the
launcher stops listing them. Results are retained across restarts in the cache
directory and reused only under an identical scanner configuration.

## Change detection

Each scanner names directories and the file names that
matter in them. They are watched with inotify, non-recursively; unrelated
activity (downloads, shader caches, API caches) never wakes the worker. A burst
of changes is scanned once it is quiet for 2 s (at most 10 s after it starts),
no sooner than 15 s after the source's previous scan, and only that source is
scanned. Watches are re-armed after every scan, which follows replaced,
unmounted and newly created directories; a queue overflow marks every source
changed. Every `[library].poll_interval_secs`, a stat-only fingerprint of each
source's metadata is compared, covering what inotify cannot report. Units that
failed to parse are retried after 2, 5, 15, 30 and 60 s. A source with stale
entries is scanned when their seven days are over, since a missing drive reports
no change. Without `[library].auto_refresh`, only a start and a rescan
(`POST library/rescan`) drop them. A rescan scans everything at once.

## Identity

Manual entries keep the ID earlier releases derived from the title
(SipHash-1-3 of the title, implemented in `identity.rs` so a toolchain update
cannot renumber them). Discovered entries are keyed by launcher identity
(`steam:620`, `heroic:legendary/Fortnite`, `lutris:<slug>`, `epic:<namespace>:<item>`, `bottles:<program ID>`, `faugus:<game ID>`, desktop file ID); a
new key takes the title-derived ID when it is free, so the first run after an
upgrade reports the IDs clients already know, and a collision gets a
SHA-256-derived ID instead. The assignment is recorded in `library.toml`, so
renames, reinstalls, reordering and restarts keep it. An ID of a removed game is
not reused for another title; at most 10,000 records are kept, removed visible
entries first. A file written by a newer version is used but never rewritten; a
corrupt one is moved aside. Hiding or showing an application, or restoring those
choices from a backup, takes effect only once it is saved: with a full disk or a
newer version's file the request fails and the list stays as it was.

A game in a profile has the ID that it has or had in this PC's own catalog. One that was never here
gets a SHA-256-derived ID, recorded like that of a removed entry, so that it is the same in every
profile and stays when the game is installed here later. Hiding a game hides it in every profile.

Steam non-Steam shortcuts come from `userdata/*/config/shortcuts.vdf`. Their
identity is `steam:<64-bit rungameid>`: the saved 32-bit shortcut app ID shifted
left by 32 bits, with `0x02000000` in the low word. The saved ID is authoritative;
it must not be recalculated from the executable and title. Scanner commands
substitute that full launch ID into `{game_id}`, while custom grid art and
Steam's game-state logs use the saved 32-bit ID. Store games retain their
existing identities. Steam owns shortcut launch options and Proton setup.

## Reconciliation

`catalog.rs` applies these rules: manual entries first; a discovered entry
with a manual entry's title is shadowed by it; a launcher shortcut to an entry
another scanner provides, or the same identity found twice, is a duplicate;
hidden entries keep their ID but are not offered; equal titles from different
launchers get the launcher's name appended.

Persistent `[[application_override]]` settings are applied centrally after
original title shadowing, alias/shortcut deduplication, ID assignment and
visibility, but before final title disambiguation. Each scan still stores the
original application metadata; only the published entry's launch configuration
is changed. An override therefore cannot change which game owns an ID or make a
duplicate shortcut launchable. An override title matching a manual title is
suffixed rather than shadowing the discovered entry a second time. Settings are
loaded from configuration at startup, and survive a game being absent. See
[configuration](CONFIGURATION.md#application_override) for the merge rules.

## Box art

Entries carry ordered candidates (launcher art, then icons, then a
theme icon named like the title). `/appasset` renders the first one that
decodes on a blocking thread, at most two at a time, letterboxed to Moonlight's
tile, and caches the PNG keyed by the source's path, size, mtime and inode
(128 MiB / 2,048 files, least recently used first). Undecodable sources are
skipped until they change. Nothing is fetched from the network. A picture in a
[profile's](PROFILES.md#what-a-client-is-offered) folder that leads out of it is not used.

## Play times and collections

The native API tells clients when and how long a game was played, and which
collections it is in (`app_scanner/play_data.rs`):

| Launcher | Source |
| --- | --- |
| Steam | `localconfig.vdf` and the cloud storage of the account whose settings changed last. Dynamic collections are left out, since only Steam can apply their rules, and so is the user's "hidden" one. A non-Steam game's last start comes from that account's `shortcuts.vdf`: the settings hold only how long it was played. |
| Lutris | `lastplayed` and `playtime` in `pga.db` |
| Heroic | `store/timestamp.json`, for the games of all its stores |

Other launchers' games have none. A configured `[[application]]` that starts a Steam,
Lutris or Heroic game has that game's.

Launchers write these files all the time, so they are neither watched nor part of the
catalog: a client's request reads them, and only again after a change. Pyroshine never
writes to them.

## Updates

The native API also tells which Steam games have an update to download first
(`app_scanner/updates.rs`). It comes from `StateFlags`, `BytesToDownload` and
`BytesDownloaded` in the manifests, which a scan reads anyway:

- A request reads no manifest (except of a client's [profile](PROFILES.md)), so a library on a sleeping or unmounted disk does not
  delay it. What it tells is as old as the last scan: up to 25 seconds during a download.
- The updates are published beside the catalog, not in it. A running download therefore
  changes neither the catalog nor its cache on disk.
- Steam leaves the flags as they are when it is closed during a download. Such an update is
  waiting, not running, unless a process named `steam` of this user exists.
- A manifest or library folder that cannot be read has no update, although its games stay
  in the catalog. With `[library].auto_refresh` off, nothing has one.

Other launchers' files do not say what they have to download.

## Validation

- The `app_scanner` unit tests cover each launcher's parser, identities
  (`identity.rs`), reconciliation (`catalog.rs`), change watching
  (`watch.rs`), box art and the worker (`service_tests.rs`).
- `moonshine-library` runs the library against a configuration without a
  server, with its IDs and caches in a temporary directory, and reports what
  it found and what it cost. `--follow 120` keeps it running for two minutes
  and reports every change while you install or remove a game:

  ```sh
  cargo run --release -p moonshine-tools --bin moonshine-library -- ~/.config/moonshine/config.toml --follow 120
  ```

- On a host with Steam, install or remove a small game while the server runs:
  it should appear in or leave **Applications** and the client's list within
  about 15 seconds. Hide a game and restart: it stays hidden with the same ID.
- [Client integration](CLIENT_INTEGRATION.md#validation) covers the launcher
  identities clients read.
