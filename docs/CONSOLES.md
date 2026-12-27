# Consoles

A console is a small machine of its own for one person, inside the PC: a home folder that takes
the place of the host's in the [application sandbox](CONFIGURATION.md#sandbox), with its own
Steam sign-in, settings and saves. This guide describes what a console consists of, who owns
which part, and the contracts between them.

| Term | Meaning |
| --- | --- |
| Host | The account that runs Pyroshine, with its real home folder. Applications run there unless a console is named |
| Console | A home folder of its own with a record: name, color, view, shared games |
| Shared library | A Steam library folder whose games consoles can play without installing them |
| Layer | A console's own folder with its changes to a shared library |

Everything runs under the host's user ID. Consoles are kept apart by what they see, not by the
kernel's user checks: this separates the people of one household, and like the sandbox it is no
security boundary.

## The default is no console

An install without consoles behaves as if they did not exist. Every change here keeps these rules:

- Applications run in the host unless a console is named by the application, its scanner or the
  client. A newly paired client names none.
- Creating a console changes nothing for clients that were not given it.
- Without a console, no file, event or list entry about consoles is written or sent. The state file has no
  `[consoles]` table and the management document is empty.
- Consoles need no additional package, privilege or user account.

## Identity and files

A console's **id** names its folders and never changes. The rules are those of a sandbox profile
(`sandbox::profiles::validate_name`): at most 64 of the characters `A-Z a-z 0-9 _ - .`, not
starting with a dot. Pyroshine makes the id from the first name (`Alex` becomes `alex`); renaming a console
keeps it. `@host` stands for the host where a list of consoles needs it, and can never be an id.

| Path (in the data directory, default `~/.local/share/moonshine/`) | Content |
| --- | --- |
| `profiles/<id>/` | The home folder, which the sandbox mounts over the host's. The first launch makes it |
| `consoles/<id>/layers/` | Changes to shared libraries outside the home folder |
| `consoles/<id>/shared.toml` | What the last sync with the shared libraries did |
| `state.toml`, `[consoles.<id>]` | The record |

`[consoles] layers_dir` moves `consoles/`. It may be a folder that also holds other things, so
Pyroshine only ever deletes `layers` and `shared.toml` in `<layers_dir>/<id>/`.

A console exists when any of these names its id: a record, a folder in `profiles/`, a client's
`console` setting, or the `console` of a configured application, scanner or override. The last
two get their folder with the first launch.

## The record

```toml
[consoles.alex]
name = "Alex"
color = "#3f7fd0"
view = "short"
shared_games = "all"
created_at = 1766772000
```

| Field | Values | Meaning |
| --- | --- | --- |
| `name` | 1 to 40 characters | Shown to people. No two consoles are given the same name, whatever the capital letters. A restored backup can still bring one, so nothing identifies a console by its name |
| `color` | `#rrggbb`, optional | Shown with the name |
| `view` | `"short"`, `"whole"` | What the sandbox shows: only the system, the console's home and `[consoles] extra_folders`; or the whole file system except the host's home folder |
| `shared_games` | `"all"`, `"none"`, list of Steam app IDs | Which games of `[consoles] shared_libraries` the console has |
| `created_at` | seconds since 1970, optional | Absent for a home folder from before there were consoles |

Names in a record that this version does not know stay in the file. A value that it cannot read
counts as missing.

A missing record, and a missing `view` or `shared_games`, means what sandbox profiles always did:
the id as the name, `view = "whole"`, `shared_games = "none"`. A console made through the
management interface starts with `"short"` and `"all"`. So a profile folder from an earlier
version is a console that behaves as before, and it gets a record with its first change.

## Which console an application runs in

1. The `console` of the application, its override or its scanner (`ApplicationConfig::profile`,
   read from `console` or its former name `profile`).
2. For Steam and its games: the client's `console` setting.
3. Otherwise the host.

`ClientList::console_of` (`webserver/client_list.rs`) decides this at launch, and the session
keeps the result. Three
[client settings](MANAGEMENT.md#manage-clients) are about consoles:

| Setting | Type | Meaning |
| --- | --- | --- |
| `console` | optional id | Where Steam runs for the client. `steam_profile`, the former name, is still read from the state file, backups and API requests; only `console` is written |
| `console_choices` | list of ids and `@host` | The consoles the client may switch between from its application list. Empty: the list has no console entries |
| `console_only` | boolean | The client is offered only what runs in its console: nothing of the host, no Desktop Mode. Without a console it is offered only its `console_choices` |

The settings of a client are not trust, and unreadable ones fall back to the defaults. The
exception is `console_only`, which stays: a damaged setting must not offer a limited client the
host. For the same reason it stays when the client's console is deleted.

The state file may name a console that is gone. That is not an error: a launch makes a new, empty
home for it, as for a profile. Through the management interface a client can only be given a console that
exists; restoring a backup is exempt, because the console may come later.

## What a client is offered

`Webserver::client_list` makes the list of one client. `/applist`, `/appasset`, the native
library and `/launch` all use it, so a client can start what it was shown and nothing else, and
its two lists have the same entries with the same IDs.

| Client | List |
| --- | --- |
| Without settings for consoles | The catalog of this PC, unchanged: the same snapshot, not a copy |
| With `console` | The catalog with the games of the console's Steam in the place of the host's |
| With `console_choices` | An entry for each console in it that exists, in that order, then the list above |
| With `console_only` | Of these, the console entries and what runs in its console |

In the place of the host's Steam games means:

- What an unpinned Steam scanner found is replaced by what the same scanner finds in the console.
  An application that is pinned to a console by its scanner or an override stays, unless a scanner
  offers a game that the client's own console has too.
- A desktop shortcut to a game of the host's Steam is left out.
- Configured applications and the games of other launchers stay. They run where they did before,
  so a configured application that starts Steam or a Steam game runs in the client's console.
- A game's [ID](APPLICATION_CATALOG.md#identity) and whether the operator hid it are the same in
  every console.

A **console entry** has the console's name as its title (`@host` is "This PC"), a generated cover
in its color, and an ID made from the console's, so renaming keeps it. If two consoles have the
same name, their ids are added. It starts what the first configured application that starts Steam
without a game runs, with its hooks and settings; without one, the command of the first Steam
scanner with `steam://open/bigpicture` in place of the game.

A launch of a console entry is a launch like any other: permissions, the confirmation before it
replaces another application, and the check for a Steam that is already open apply. Once the
application runs, the console becomes the client's `console`, if it is still one of its choices. A
launch that fails changes nothing, and neither does resuming a session of a console entry.

The games are read when a client asks for its list or launches (`app_scanner/console.rs`,
`app_scanner/service/console.rs`): the manifests, shortcuts and art in the console's home folder,
and the manifests in `layers/<library>/steamapps/`. Without a change in the files, that costs a
few file attributes. A console's Steam knows its home folder by the path of the host's, so
paths and links from its files are translated first (`ConsoleFolders::locate`). Of the libraries
outside the home folder that Steam lists, a shared one is read from the console's layers, and
another one only if the console sees it. Until Steam has downloaded a game's art in the console,
the host's is used.

## The registry

`consoles.rs` owns the records and the files. `Consoles::open` is cheap and needs the persistent
state and the checked configuration.

| Function | Use |
| --- | --- |
| `record(id)` | The settings a launch goes by, whether the console exists or not |
| `get(id)`, `list()` | The consoles that exist |
| `home(id)`, `layers(id)`, `sync_record(id)` | Its paths |
| `check_client_settings(new, current)` | Whether every console that the new settings name anew exists |
| `create`, `change`, `restore` | Write a record. Only the management interface changes consoles |
| `reset`, `remove` | Take files out of the way; see below |
| `measure(id, cancelled)` | The space of the home and of the games in it |

`ClientManager::change_settings` changes single client settings, for example `console` when a
client switches, without overwriting another change.

## Reset and delete

| | Deletes | Keeps |
| --- | --- | --- |
| Reset | Everything in the home folder except the games: sign-ins, settings, saves, Proton prefixes | `steamapps/common` and the `appmanifest_*.acf` files of every Steam library in the home folder, `compatibilitytools.d`, the layers, the record |
| Reset with the games | The home folder's content, the layers and `shared.toml` | The record |
| Delete | All files and the record | The shared libraries, which no console can change |

- Both are refused while a session runs in the console or a session is still stopping. They hold
  the authorization gate from that check until the files are out of the way, so no client's launch falls
  between.
- A folder is first renamed to `.pyroshine-removed-…` beside itself, which is instant, and then
  deleted in the background. What a restart interrupts is deleted at the next start.
- Deleting is refused while the configuration names the console, because the next launch would
  make it again, and while a client names it, unless the caller asks to clear those settings too.
- Links are never followed. A home folder that is a link itself is refused.

## Configuration

[`[consoles]`](CONFIGURATION.md#consoles) holds what all consoles share: `shared_libraries`,
`extra_folders` and `layers_dir`. `ConsolesConfig::library_folders`, `extra_folders` and
`layers_dir` return them expanded and checked.

## Management contract

The documents are in `moonshine-management/src/dto.rs`, the operations in
`management/consoles.rs`. See [management architecture](MANAGEMENT_ARCHITECTURE.md) for what both
transports have in common.

| D-Bus | HTTP (`/api/v1/`) | Document |
| --- | --- | --- |
| `GetConsoles` | `GET consoles` | `ConsolesSnapshot` |
| `CreateConsole(console)` | `POST consoles` with `NewConsole` | returns `Console` |
| `ChangeConsole(id, settings)` | `POST consoles/change` `{id, settings}` with `ConsoleSettings` | returns `Console` |
| `ResetConsole(id, remove_games)` | `POST consoles/reset` `{id, remove_games}` | — |
| `DeleteConsole(id, clear_clients)` | `POST consoles/delete` `{id, clear_clients}` | — |
| `GetSharedGames` | `GET consoles/games` | `SharedGamesSnapshot` |
| `ConsolesChanged` | event `consoles`; also `consoles` in the overview | `ConsolesSnapshot` |

| Error | When |
| --- | --- |
| `invalid` | An unusable name, color or list; a client setting that names an unknown console |
| `not_found` | No such console |
| `conflict` | The name is taken; a session, a client or the configuration uses the console; its home folder is a link |

Sizes are measured off the request path: asking for the consoles starts it when they are missing
or older than ten minutes, and `ConsolesChanged` brings them. Reading the attributes of every file
would disturb a game, so nothing is measured while a session runs.

The running session (`SessionDetails::console`) and the session history
(`HistoryEntry::console`) name the console by id and by the name it had then. A settings backup
holds the records but no console's files. A support bundle shows ids and names as
`<console-N>` and `<console-name-N>`.

## Validation

- `consoles/tests.rs` and `consoles/files.rs`: ids, records, unknown names, every refusal, what a
  reset keeps, links, sizes, and that an install without consoles has and writes nothing.
- `state.rs` and `clients/settings.rs`: a state file from before consoles keeps its meaning and
  its bytes; the former name is read and replaced.
- `webserver/client_list_tests.rs`: the lists of a client without settings byte for byte, and what
  each setting changes, in `/applist` and the native library alike; who may open which console.
- `app_scanner/console_tests.rs`, `app_scanner/service_tests.rs`: which games a console has, links and
  paths in its home, IDs across consoles and restarts.
- `management/web/tests.rs` and `management/dbus_tests.rs`: every operation over both transports,
  a running session's console, backups with and without consoles.
- `web/src/api/consoles.fixture.json` is a document as the server sends it, for the web
  interface's tests; `the_ui_fixture_is_a_valid_document` checks it.
- By hand, with a signed-in Steam: reset a console that installed a game. Steam must ask for the
  sign-in again and then show the game as installed.
