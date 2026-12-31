# Profiles

A profile is a small machine of its own for one person, inside the PC: a home folder that takes
the place of the host's in the [application sandbox](CONFIGURATION.md#sandbox), with its own
Steam sign-in, settings and saves. This guide describes what a profile consists of, who owns
which part, and the contracts between them.

| Term | Meaning |
| --- | --- |
| Host | The account that runs Pyroshine, with its real home folder. Applications run there unless a profile is named. People read of it as the **Main profile**, because to them it is one more place to play in |
| Profile | A home folder of its own with a record: name, color, view, shared games |
| Shared library | A Steam library folder whose games profiles can play without installing them |
| Layer | A profile's own folder with its changes to a shared library |

Everything runs under the host's user ID. Profiles are kept apart by what they see, not by the
kernel's user checks: this separates the people of one household, and like the sandbox it is no
security boundary.

## The default is no profile

An install without profiles behaves as if they did not exist. Every change here keeps these rules:

- Applications run in the host unless a profile is named by the application, its scanner or the
  client. A client that is assigned to no profile, as every newly paired one, has the Main profile.
- Creating a profile changes nothing for clients that were not assigned to it.
- Without a profile, no file, event or list entry about profiles is written or sent. The state file has no
  `[profiles]` table and the management document is empty.
- Profiles need no additional package, privilege or user account.

## Identity and files

A profile's **id** names its folders and never changes. The rules are those of a sandbox profile
(`sandbox::profiles::validate_name`): at most 64 of the characters `A-Z a-z 0-9 _ - .`, not
starting with a dot. Pyroshine makes the id from the first name (`Alex` becomes `alex`); renaming a profile
keeps it. `@host` stands for the host where a list of profiles needs it, and can never be an id. No
profile can be given the name `Main profile`.

| Path (in the data directory, default `~/.local/share/moonshine/`) | Content |
| --- | --- |
| `profiles/<id>/` | The home folder, which the sandbox mounts over the host's. The first launch makes it |
| `profile-layers/<id>/layers/<library>/` | The profile's own files, in `steamapps`, for a shared library outside the home folder |
| `profile-layers/<id>/layers/work/` | A folder for each layer that only the kernel uses |
| `profile-layers/<id>/shared.toml` | What the last sync with the shared libraries did |
| `state.toml`, `[profiles.<id>]` | The record |
| `profiles.toml` | [A copy](#running-an-older-version) of the records and of the client settings about profiles |

`[profiles] layers_dir` moves `profile-layers/`. It may be a folder that also holds other things, so
Pyroshine only ever deletes `layers` and `shared.toml` in `<layers_dir>/<id>/`.

A profile exists when any of these names its id: a record, a folder in `profiles/`, the
settings of a client that is assigned to it, or the `profile` of a configured application, scanner or override. The last
two get their folder with the first launch.

## The record

```toml
[profiles.alex]
name = "Alex"
color = "#3f7fd0"
view = "short"
shared_games = "all"
created_at = 1766772000
```

| Field | Values | Meaning |
| --- | --- | --- |
| `name` | 1 to 40 characters | Shown to people. No two profiles are given the same name, whatever the capital letters. A restored backup can still bring one, so nothing identifies a profile by its name |
| `color` | `#rrggbb`, optional | Shown with the name |
| `view` | `"short"`, `"whole"` | What the sandbox shows: only the system, the profile's home and `[profiles] extra_folders`; or the whole file system except the host's home folder and the [services in `/run`](ARCHITECTURE.md#what-keeps-sessions-apart) |
| `shared_games` | `"all"`, `"none"`, list of Steam app IDs | Which games of `[profiles] shared_libraries` the profile has |
| `empties_itself` | `true`, or absent | The profile is [emptied after each use](#emptied-after-each-use). Only with the short view |
| `to_empty` | `true`, or absent | Not a setting: it was used and not emptied since |
| `created_at` | seconds since 1970, optional | Absent for a home folder from before 0.27, also after its settings change |

Names in a record that this version does not know stay in the file. A value that it cannot read
counts as missing.

A missing record, and a missing `view` or `shared_games`, means what the sandbox profiles of the
versions before 0.27 always did: the id as the name, `view = "whole"`, `shared_games = "none"`. A
profile made through the management interface starts with `"short"` and `"all"`. So a profile
folder from a version before 0.27 behaves as before, and it gets a record with its first change. It
also keeps the PC's system bus and services. A profile that was made by 0.27 or later
(`created_at`), or has the short view, does not get them (`ProfileRecord::is_kept_apart`): that one
has an empty system bus of its own. If you give a profile from before 0.27 the short view, it does
without them for as long as it has that view; back on the whole view it has the system bus again.

An id that only the configuration or a device names, with neither a record nor a home folder, is a new
profile: its first launch or change records it with `created_at`. A home folder that cannot be looked
at does not count as missing, and neither does one behind a link that leads nowhere. But a disk with
the profiles that is not mounted, with an empty folder in its place, cannot be told from a PC without
profiles: a profile from before 0.27 that is launched then is recorded with `created_at`, and does
without the system bus from then on. To undo that, remove its `created_at` from `state.toml` while
Pyroshine is stopped.

What a profile with an empty system bus does without:

- Steam asks NetworkManager for the network devices, so in a profile it shows its "no network" icon
  although it is online.
- Applications that need UPower, BlueZ, NetworkManager or logind do not get them. Run those, and whole
  desktops, in the host or in a profile from before 0.27.

## Which profile an application runs in

1. The `profile` of the application, its override or its scanner (`ApplicationConfig::profile`,
   read from `profile`, or from `console` as the prereleases of 0.27 named it).
2. For Steam and its games: one of the profiles that the client is assigned to.
3. Otherwise the host.

`ClientList::places` (`webserver/client_list.rs`) gives the profiles where a client may start an
application, and the session keeps the one it was started in. For Steam itself these are all profiles of the
client, and for a game those that have it. A configured application that starts a game of Steam
counts as that game, or as Steam if none of the client's profiles has the game. Everything else has
one place.

If there are several, the player [chooses in the stream](#the-selection-in-the-stream). A launch that works
makes its profile the one used last (`Webserver::remember_profile`), but not one of an application that
has a single place by its configuration. Resuming never asks: the session has its profile.

## The selection in the stream

A launch that has several profiles makes the session and its stream like any other, but starts no
application. The stream shows the profiles, with the one used last first and selected, then the Main
profile, then the others by name. The application starts in the same session after the choice. So this works with
every client. A launch in a single profile that has a [PIN](#the-pin-of-a-profile) is a selection too, with that one
choice: it begins with the number pad.

| Part | Where |
| --- | --- |
| What the web server, the session, the control stream and the window share: `ProfileSelection` | `session/profile_choice.rs` |
| What an input does, the layout for a size, the time limit | `profile_choice/screen.rs` |
| The picture, drawn with the CPU when something changed; text in any script; the profiles' icons | `profile_choice/picture.rs`, `text.rs`, `icons.rs` |
| The window: a Wayland client of the session's own compositor, on a thread | `profile_choice/window.rs` |
| The session without an application, and the start after the choice | `session/manager/choosing.rs` |
| What may start, and what happens after each answer | `webserver/choosing.rs` |

**Input.** Keyboard, mouse and touch reach the window through the compositor's seat. The control stream shows it
the client's controllers (`ProfileSelection::controller`) before their virtual pads get the same, so
they work where no pad can be made. What is held when a controller is first seen does nothing: it may be the press
that started the stream.

| Device | Move | Choose | Leave |
| --- | --- | --- | --- |
| Controller | D-pad or left stick | A | B |
| Keyboard | Arrows | Enter or Space | Escape |
| Mouse, touch | Point | Click or tap | **Leave** |

On the number pad of a PIN the same inputs move over the keys and press them, and B or Escape takes the last digit
back, then leaves the pad. Ten more buttons of a controller type a digit each (`Held::ACTIONS`), and so do the
digits of a keyboard; see [the PIN of a profile](#the-pin-of-a-profile).

**After the choice.** The web server decides again, with the authorization gate that every launch takes: it makes the
client's list, and only what that still offers in this profile starts. The operator may have
changed it, or deleted the profile. The session gets its profile before anything is started, so from then on nobody can reset
or delete that. Everything that a launch does in a profile (the check for a Steam that is already open, emptying, the
sync, stopping a copy) comes now, and not before. The screen shows what starts, until the
application has a window. If it does not start, the session is in no profile again and the player can
choose another one. The screen then has only a fixed sentence for the kind of failure (`for_player`): the
player may be a child or a visitor, and the message for the operator can name files, users and commands
of the PC. That goes to the log and the management interface.

**The end.** Leaving ends the session, also while the application is being started, and so does nobody touching anything for 5
minutes; the last one is counted down on the screen. If the client leaves, the session ends 10
seconds later. Until then the same client may resume, and the selection goes on. No other client
may resume it or take it over: the profiles on the screen are not its own. A client that launches something ends its
own selection without the question whether to close the running application, as nothing runs.

**While it lasts** the session has no profile: `SessionDetails::choosing_profile` says so, the session history gets the
profile after the choice, and the time counts as nobody's play time. A browser cannot join.

Each profile has the badge of the web pages: its [icon](#icons), or its letter on its color, with the same stepped
corners. The window's thread reads and decodes the icons once when it opens, which neither the launch nor the
stream waits for. It takes only a PNG of the size that the registry makes, and shows the letter for anything else.
An icon that changes meanwhile is seen the next time.

Names are other people's text. They get two lines in their card and nothing outside of it, whatever is in
them. A subset of Noto Sans (`moonshine-core/assets/fonts`, SIL Open Font License) is built in for Latin,
Greek and Cyrillic. For other scripts the fonts of the PC are read, which takes some 100 ms; without a font that has them
the letters are boxes. The subset was made with `pyftsubset --no-hinting --layout-features=kern,mark,mkmk,ccmp,locl
--name-IDs='*'` for the ranges in `text.rs` (`is_built_in`).

## The PIN of a profile

A profile, and the Main profile while there are other profiles, can have a PIN of four digits. The operator sets it
in the web interface; the player types it in the stream before something starts in the profile. It keeps the people
of a household out of each other's profiles on a device that several of them use. It is no protection against
somebody with time: four digits are 10,000 PINs.

| Part | Where |
| --- | --- |
| The PIN, how it is stored and compared, the count of wrong tries | `profiles/pin.rs` |
| Which profile has one, setting and trying it: `Profiles::has_pin`, `set_pin`, `try_pin` | `profiles.rs` |
| The number pad: keys, digits, what the player is told | `profile_choice/screen.rs` (`View::Pin`), `picture.rs` |
| The buttons of a controller that are digits, and their names | `profile_choice.rs` (`Held::ACTIONS`, `Names`) |
| When a launch asks, and the check after each answer | `webserver/choosing.rs` (`asks`, `follow_selection`) |

**Stored.** `pin` in the profile's record, and `main_profile_pin` in `state.toml` for the Main profile, are
`pbkdf2-sha256$<iterations>$<salt>$<hash>`: PBKDF2-HMAC-SHA256 with 600,000 iterations and a random salt of 16
bytes. The PIN itself is stored nowhere and never logged. A value that cannot be read still counts as a PIN that
nothing matches, so a damaged state file opens no profile; the operator sets the PIN again. `pin` is not part of
`ProfileSettings`: a change of the profile and a reset keep it, a copy of the profile has none, and a backup has
none. Deleting the profile deletes it. The Main profile's PIN counts only while there are other profiles, and
cannot be set without one: alone it would stand before everything on this PC, with no profile that shows there is
one to take away. It is deleted with the last other profile, where one without a record counts too: a folder from
an earlier version, or an id that only the configuration or a client names. Both are in
[the copy for older versions](#running-an-older-version), which brings them back after a stable version ran. A
prerelease of 0.27 from before the PINs keeps that copy itself and does not know the Main profile's PIN, so that one
is gone after it ran; the PINs of the other profiles stay.

**Asked.** `Webserver::asks` decides for a launch: several profiles, or one profile with a PIN and an application
of Game Mode. The window shows a lock on each profile that had a PIN when the selection was made, and opens the
number pad instead of answering when one is chosen. It only collects digits. The fourth digit is the answer,
`Answer::Profile(index, Some(pin))`, and `follow_selection` tries it (`Profiles::try_pin`, off the async workers,
because it takes a moment on purpose) before anything else of the start. Whatever the window knew or sends, a profile
that has a PIN at that moment starts nothing without it: an answer without a PIN gets `PinReply::Needed`, and the
window opens the pad.

| Not asked | Why |
| --- | --- |
| A session that runs, when the client that started it comes back or another client of the profile continues it | Nothing starts, and no window of ours is on the screen. [All other clients are refused](#who-may-go-on-with-a-session) |
| Desktop Mode | There is no compositor of ours to show a window in. The operator chooses per device who has Desktop Mode |
| A start on the Play page of the web interface | Whoever is signed in there can set and remove every PIN |

**Wrong tries** are counted for each profile, for all clients together, in memory. After the fifth wrong PIN in a
row, every further try needs a wait of 60 seconds first, during which nothing is compared, the right PIN neither.
The right PIN, 15 minutes without a try, a new PIN or a restart forget the count. The window shows the wait and
takes no digits meanwhile; the player can go back and choose another profile. The wait is logged for the operator
(`pyroshine::audit`).

**The number pad.** Each key shows its digit and the button that types it, by the names of the controller that
arrived last (`ProfileSelection::controller_arrived`); a PlayStation controller gets its own. The triggers count
from 160 of 255 and release below 96. Typed digits are shown as dots, and the fourth one is sent at once. The Guide
button is left out, because clients keep it for themselves; paddles, the touchpad and the other extra buttons are
left out because not every controller has them. After a wrong PIN the pad starts anew, and a press of A only takes
the words away, so that it does not type a digit that nobody sees. What the web server says of a PIN names the choice
that it was sent for, and the pad takes it only while it waits for that answer. Until then there is no way back to
the choices: if the PIN is right, the application starts, and a second choice could not. A selection with a single
profile can be left all the time, which ends the start.

| Digit | Xbox | PlayStation |
| --- | --- | --- |
| 1 | X | Square |
| 2 | Y | Triangle |
| 3 | LB | L1 |
| 4 | RB | R1 |
| 5 | LT | L2 |
| 6 | RT | R2 |
| 7 | LS (left stick click) | L3 |
| 8 | RS (right stick click) | R3 |
| 9 | View | Create |
| 0 | Menu | Options |

`web/src/components/ProfilePin.tsx` shows the same table to the operator; `DIGIT_BUTTONS` there and
`Held::ACTIONS` must stay the same.

## The profiles of a client

A client is assigned to any number of profiles, of which the Main profile can be one. What it is
offered follows from that alone. Three [client settings](MANAGEMENT.md#manage-clients) hold it:

| Setting | Type | Meaning |
| --- | --- | --- |
| `profile_choices` | list of ids and `@host` | The profiles that the client is assigned to, at most 32 |
| `profile` | optional id | The one that it used last, or if it used none yet the first. Absent: the Main profile |
| `desktop_mode` | boolean, `true` | Whether the client is offered [Desktop Mode](DESKTOP_MODE.md). It only matters for a client that has the Main profile |

- A client that is assigned to nothing has the Main profile. The first profile it gets takes the place of that. To have
  both, it is assigned to the Main profile too.
- One that loses its last profile is assigned to nothing, so it has the Main profile again, with everything that comes
  with it. This is also so when the profile is deleted. There is one rule for both: a client that is
  silently offered nothing would look broken, and no list on the page could explain it. The
  interface names these clients before it does either.
- `ClientSettings::settle` keeps one form: `profile` is always one of `profile_choices`, and is absent only if the Main
  profile is one. It is applied to whatever is read or written, so callers may set either.

The settings of a client are not trust, and unreadable ones fall back to the defaults. The
profiles are the exception, because they are what keeps a client from the host. Each is read by itself: a damaged
bitrate does not touch them, and if nothing readable is left of them, the client is assigned to
`@none`. That stands for no profile at all, not even the Main profile, and such a client is offered nothing until it
is assigned to a profile. No operation takes a client there. An unreadable `desktop_mode` is `false`.

Through the management interface a client can only be given a profile that exists; restoring a backup
is exempt, because the profile may come later. A launch in a profile that is gone makes a new,
empty home for it.

### In the state file

The names are those that earlier versions know, so that they still run Steam where it belongs:

| Assigned to | Stored in `[client_settings.<fingerprint>]` |
| --- | --- |
| Nothing | Nothing |
| One profile | `steam_profile = "alex"`, and nothing else |
| Several, or the Main profile | `profile_choices` with all of them, and the one used last as `steam_profile` unless it is the Main profile |
| `@none` | `profile_only = true` |

`steam_profile` is the former name of `profile`. It and `profile_only` are still read from backups
and API requests, and never written there. The same goes for the [names of the prereleases of
0.27](#names-of-the-prereleases-of-027). What the versions wrote that had one profile with
choices and a limit is read so that no client gets more than it had there:

| Stored | Assigned to | Compared with before |
| --- | --- | --- |
| `steam_profile` alone | That profile | The client loses the host's other applications and Desktop Mode, which it had beside the profile. To add the Main profile instead would have given it the host's Steam |
| `steam_profile` and `profile_choices` | All of them | The host's applications only stay if `@host` is a choice |
| `profile_choices` without `steam_profile` | All of them and the Main profile | It was in the host, or an older version put it back there |
| Any of these with `profile_only = true` | The same without the Main profile | `@host` was only the entry for the host's Steam, without its other applications |
| `profile_only = true` without a profile | `@none` | It was offered nothing, or only that entry |

## Running an older version

A version writes `state.toml` with the names that it knows, so an older one drops the rest: every
version before profiles the records, and one before settings for clients those settings too. Coming back
to this version must not show a profile more of the PC, or free a limited client.

- `state/profile_copy.rs` keeps the records and the client settings about profiles in
  `profiles.toml` too, a file that older versions never touch.
- `state.toml` then has `profiles_saved = true`. Older versions drop this mark. While it is there
  the state file is right, whatever the copy says. Without it, what is missing comes back from the
  copy at the next start, with a line in the log.
- What the older version changed counts: the profile that it set for a client, or cleared. To
  tell cleared from dropped, a client with a profile has `profile_only` in the state file even if it
  is false; a version that knows `steam_profile` keeps that name. One that clears it for a client with several profiles
  means the Main profile, which that client then has as well.
- A client that was revoked meanwhile gets nothing back. The copy goes by the certificate's
  fingerprint, and drops the clients that are not paired.
- The copy is written before the state file, and deleted before the mark goes, so that a deleted
  profile does not come back after an interruption. If the state file cannot be written, the copy
  stays as it was, so that a change that failed does not come back from it.
- At the start after an older version ran it is the other way round: the copy may be the only file
  with the records, PINs and limits. So it is neither changed nor deleted until the state file has them. If
  that cannot be written, the server does not start, and the next start tries again.
- A profile that empties itself still does, and one that was to be emptied still is. What an older
  version runs in it is not noted, so that goes only after the next use here.
- Without a record or a client with several profiles there is neither copy nor mark. A single profile in a
  client's settings is what older versions know. `desktop_mode` is in the copy if there is one; without profiles
  it is like the client's other settings.

While the older version runs, a client's Steam still uses the profile's home folder if that
version has Steam profiles for clients, but always with the whole view and without the shared
games, and it has everything of the host. Bitrate and other settings and the permissions of clients are
not in the copy: a version that does not know them drops them for good.

### Names of the prereleases of 0.27

The prereleases of 0.27 called a profile a console. What they wrote is read under today's names
(`state/former_names.rs`), and a name of today wins where a file has both:

| Where | Prerelease | Today |
| --- | --- | --- |
| `state.toml` | `[consoles.<id>]`, `consoles_saved`, `main_console_icon` | `[profiles.<id>]`, `profiles_saved`, `main_profile_icon` |
| `[client_settings.<fingerprint>]` | `console_choices`, `console_only` | `profile_choices`, `profile_only` |
| Beside the state file | `consoles.toml`, `console-icons/`, `consoles/` | `profiles.toml`, `profile-icons/`, `profile-layers/` |
| `config.toml` | `[consoles]`; `console` of an application, scanner or override | `[profiles]`; `profile` |
| A backup | `consoles`, `main_console_icon`; `console`, `console_choices`, `console_only` of a client | `profiles`, `main_profile_icon`; `profile`, `profile_choices`, `profile_only` |
| The session history | `console` in a session's record and in its play time | `profile` |

The state file and the files beside it get today's names with the first start. In the
configuration file, `[consoles]` gets its name with the first save through the management
interface, and an application, scanner or override when it is changed there; `console` is read
until then. The session history keeps what it has, and is read by both names. The management API,
its D-Bus methods and its error codes only have today's names.

`[consoles] layers_dir` keeps its value, so only the default folder `consoles/` is renamed. If
you set `layers_dir` to that default folder yourself, set it to `profile-layers/` now.

A prerelease that runs after that finds no profiles: it does not know the new names. The
profiles are back with the next start of this version, together with the records of the consoles
that were made in the prerelease. The files that the prerelease wrote under its names beside
today's (`consoles.toml`, `consoles/`, `console-icons/`) stay where they are and are not read.

## What a client is offered

`Webserver::client_list` makes the list of one client. `/applist`, `/appasset`, the native
library and `/launch` all use it, so a client can start what it was shown and nothing else, and
its two lists have the same entries with the same IDs.

| Client | List |
| --- | --- |
| Assigned to nothing, or to the Main profile alone | The catalog of this PC, unchanged: the same snapshot, not a copy |
| Assigned to one other profile | What runs in it: the games of its Steam, configured applications that start Steam or a Steam game, and what the configuration runs in this profile |
| Assigned to several | What each of them has, every application once. With the Main profile, that is the whole catalog of this PC |

- Without the Main profile the client gets nothing of the host: none of its games, no other applications and no
  Desktop Mode. With it, `desktop_mode = false` still leaves Desktop Mode out.
- A profile's list (`app_scanner/service/profile.rs`) has what the same scanners find in the profile in the place of what an
  unpinned Steam scanner found in the host. An application that is pinned to a profile by its scanner or an
  override stays, unless a scanner offers a game that the profile has too. A desktop shortcut to
  a game of the host's Steam is left out.
- A game's [ID](APPLICATION_CATALOG.md#identity) and whether the operator hid it are the same in
  every profile, so a client's saved settings for it stay valid wherever it runs.
- In a list of several profiles, games are sorted by title. If two of them have different things with one title, such
  as the shortcuts that two people added to their Steam, the profile's name is added. The native API shows the
  play times and downloads of a game from the profile used last, if that has any.

The games are read when a client asks for its list or launches (`app_scanner/profile.rs`,
`app_scanner/service/profile.rs`): the manifests, shortcuts and art in the profile's home folder,
and the manifests in `layers/<library>/steamapps/`. Without a change in the files, that costs a few
file attributes. A profile's Steam knows its home folder by the path of the host's, so paths and
links from its files are translated first (`ProfileFolders::locate`). Its Steam is where the Steam
that starts there installs itself, which need not be the folder that the scanner reads on the host.
So that folder and the usual ones (`STEAM_FOLDERS`) are all looked at (`ProfileFolders::steams`). A
Steam belongs to the scanner that reads its folder, and its games start with that scanner's command;
one that no scanner reads belongs to the first scanner for its kind, native or Flatpak, else to the
first one. If a scanner has several, art, shortcuts and play times come from the one with a list of
libraries. Of the libraries outside the home folder that Steam lists, a shared one is read from the
profile's layers, and another one only if the profile sees it. Until Steam has downloaded a game's
art in the profile, the host's is used.

A program in a profile can put links into its folders and write any path into a launcher's
files. So a picture that they lead to is shown only if the file is in one of these places
(`app_scanner/profile_pictures.rs`):

| Place | Rule |
| --- | --- |
| The profile's home folder and its other files | The opened file must be in them |
| Icons and programs of this PC, such as `/usr`, icon themes and Flatpak's | Kept by its path without links; only the file at that place counts later |
| Elsewhere, such as a launcher's folder on another disk | The same, and the profile must see it: with the whole view anything, with the short view `extra_folders` and the folder that the configuration names for the scanner |
| The host's home folder or another profile, by whatever way | Never, except the icon themes and Lutris covers there |

The play times of its Steam are read only from the profile's own files. The names of its games are taken as
its Steam has them. A profile's Lutris database is read from a copy in memory, because SQLite would also
open the journals beside it.

Such files can also name any number of games. A scan of a profile takes at most 5,000 games of a launcher
and leaves out ones with unusually long names. Of the recorded IDs, those of games that only profiles
have go first when there are too many.

A Steam scanner that the configuration runs in a profile with shared games or the short view
reads the same folders (`ProfileFiles`), so it finds the games that the profile has. In a profile
without either it reads the home folder as it always did, like that of the host.

### Who may go on with a session

A client without the Main profile also touches no session outside of its profiles (`Webserver::sessions_of`). It may
resume or end a session, take it over, pause it, or see what it plays only if it could start that
application in that profile, from its list as it is at that moment. The same game in a profile that it is not
assigned to is not that application, and neither is one of the host. `/resume` and `/cancel` refuse it like
a launch of an application that is not in the list; the native API as if another client had the session and this
one no permission for it. For a client with the Main profile the same holds only for a session of Desktop
Mode, if it may not have that, and for one behind a PIN.

**Behind a PIN.** While a profile has a PIN, a session in it is only for the clients that are assigned to the
profile, and for the one that launched it, whose player typed the PIN, also after another client went on with it.
The Main profile is not enough, although it is for a session in a profile without a PIN. What counts is whether
there is a PIN when the client asks, so a new PIN also holds for a session that runs. The Play page is treated like
a client with the Main profile alone: it goes on with such a session only if it was started there
(`SessionManager::stream_to_browser`). A `/launch` of the application that runs joins no session, whoever asks.

Ending is not going on: a client with the Main profile may still end such a session, with `/cancel`,
`session/close-game` or a launch of something else (`Webserver::sessions_to_end`). The Main profile is the owner's, and
a session that somebody left would otherwise keep the owner from playing. The permission to use other clients'
sessions is needed for that as always.

A client's own session stays its own when the game is no longer in the list, for example because it
was uninstalled, as long as the client is assigned to the session's profile. It can end any session
that it started itself. The permission to use other clients' sessions is needed as before. A launch may
still replace any session that this permission covers, so that a client without the Main profile can play at
all when something else was left running.

## Shared games

A profile plays the games that are installed in the shared libraries, and stores only what it
changes. `[profiles] shared_libraries` names the libraries. `"auto"` stands for the Steam in the
host's home folder with all of its library folders, `compatibilitytools.d` included.

For a shared library at `L`, a profile sees:

| Path | Content |
| --- | --- |
| `L/steamapps/common` | The shared games, with the profile's folder on top as a [layer](ARCHITECTURE.md#what-an-application-sees). Everything written goes to the profile |
| `L/steamapps`, the rest | The profile's own: manifests, Proton prefixes, shader caches, downloads, workshop items |
| `compatibilitytools.d` in Steam's folder | The custom Proton versions of the first library that has any, as a layer |

For a library in the host's home folder, the profile's own files are at the same place in its home. For
another one they are in `profile-layers/<id>/layers/<library>/`, which the short view shows at `L`, so
that Steam and Proton can write there too. In the whole view, or with an extra folder in it, `L`
stays as it is and only its `steamapps` is the profile's. Where a profile's own files are on another file system than its layers, the
kernel's folder is `.pyroshine-work` in the home, which the profile sees empty (`LaunchFolders::emptied`). In the
whole view it also sees an empty folder in the place of `layers/work/<library>/`, if that is outside of the host's home.
Both are an empty tmpfs. A folder of the disk would not do: a program could have put a link there, and `bwrap` binds
what a link leads to.

Pyroshine never writes to a shared library. A launch never falls back to a profile without its
games: if they cannot be prepared or layered, it fails and says which setting to change. The
exception is a library that is not there, such as on a disk that is not connected. Steam then
misses it as it would on any PC, and the profile keeps what it has of it.

### The sync

`profiles/sync.rs` brings a profile in step with the shared libraries: before each launch in it, and
while no session runs also when a shared game, a profile or the configuration changed, so that
the games of a profile are known before it starts, and after each session in the profile. No
session may use the profile meanwhile. It compares names, times and sizes of the manifests first and does nothing more when
they are the same as after the last sync, no session ran since (`layers/played`), and the files in
the record are unchanged.

A profile gets the chosen games and, with any game, every tool: Proton, the Steam runtimes and
Steam's redistributables. What to do with a game depends on Steam's build and parts (`Version`)
in the shared library, in the profile, and as `shared.toml` says the last sync gave it:

| Situation | Action |
| --- | --- |
| The profile does not have the game | It gets the manifest, which makes the game installed for its Steam |
| The same installation in both | Nothing. Later, in the background, files of the layer that are the same as the shared ones are deleted, which gives their space back |
| The shared library has a newer build, or any other one while the profile still has the one it was given | It gets the new manifest and the shared files: its copies and deletions of them go. Files that only the profile has stay, and so does its version of a file that the update did not change |
| The profile's Steam updated the game first | It is left alone, until the shared library catches up |
| The host removed the game, or it is no longer chosen for the profile | Its manifest and the copies of shared files go. Files that only the profile has stay, and so do its versions of files that the update rule would keep, prefixes and saves |

- A file that a game ships and also writes, such as a save or settings file in its own folder,
  follows Steam's own rule: an update replaces it only if the update changed it. While both have the same
  installation, the sync records for each file that the profile has its own version of the size
  and time of the shared one (`layers/changes.toml`). If the shared file is still that one after an
  update, the profile's version stays. Without a record the shared file wins.
- The first record of a file is made after the session in which the player changed it. If the PC
  updated the game during that session, or is still updating it, the change times (`ctime`) of the
  shared files tell which ones the update left alone: those from before the session started. No program can set
  that time, and a file that Steam writes, replaces, moves or restores gets a new one.
  `layers/played` has the start of the session and the games that Steam had not begun to update
  then, because Steam writes new files to `steamapps/downloading/<app>` first, maybe long before,
  and the identity (device and inode) of each one's folder.
  The shared file wins on any doubt: such an update had begun, another folder is in the place of
  the game's, the clock was set back or the PC restarted since, or the library is not on ext4, btrfs, XFS or F2FS.
  Two things are not noticed: a clock that was set back and forward again within the session, and a folder
  inside the game's that a person replaced by an older one with a rename.
- Nothing is recorded while the profile's own Steam has installed another build, or has begun to
  change the game (an update, another language or branch): the files may be Steam's.
- After a session the background adds a digest of the shared file's content to the record, for each 64 MiB of it. It
  tells that a file is the same after the PC installed the game again or Steam checked its files. The
  background also compares, before it syncs. A launch, a reset or a delete interrupts both,
  and they go on after the last 64 MiB. A sync before a launch compares only files up to
  64 MiB itself. A game that comes back to the profile with a longer one to compare is not in the profile
  until that is done; if the profile still had the game, the shared file wins. A shared file that
  nobody may read counts as the same. After any other error a game with such a file waits for the next try.
- One game's folder may be in another's. The record is of files, not of games, so taking back one
  game's files keeps the player's files of all games in the folder.
- The versions that stay are kept with their record when a game leaves a profile. If the profile gets
  it again, they are on top again, unless the shared file is another one by then. The digest
  tells that also after the host installed the game again.
- A shared file that a player deleted comes back with an update. No data is lost by that, and the
  game is complete.
- A game that a person removes in a profile is back with its next start, as long as it is chosen.
- A game that only the profile has is its own. If the profile had one of the shared games itself, for
  example as a sandbox profile from before 0.27, it shares that one from then on.
- An update that the host's Steam has not put in place yet stays with the host: the profile gets a
  manifest without it.
- Prefixes, shader caches, downloads and workshop items are never touched.
- The profile's list of library folders (`libraryfolders.vdf`) gets the shared libraries.
- A folder of the profile that is a link, or that holds the shared library or is in it, is
  refused: the files would not be the profile's.

### The Proton version of a shared game

If a person forces a compatibility tool for a game in the PC's Steam (**Properties → Compatibility**), Steam
installs the files that go with it: the Windows files, also of a game that has a Linux version. The shared
library has those. So the profile's Steam needs the same choice, or it replaces them with a download of the whole other version.
`profiles/compat_tools.rs` carries the choices over in every sync. Both are in Steam's `config/config.vdf`, under
`InstallConfigStore/Software/Valve/Steam/CompatToolMapping/<app>`.

| Situation | Action |
| --- | --- |
| The PC has a choice for a shared game that the profile has as it was given | The profile gets it: `name`, `config` and `priority` |
| The choice in the profile is the one that Pyroshine wrote | It follows the PC's, and goes when that one or the game goes |
| The player made another choice, or removed Pyroshine's | It stays like that. `compat_tools` in `shared.toml` records what was written |
| The profile's Steam has installed another version of the game | No new choice, because Steam would download the game once more to follow it |
| The profile does not see the tool | It is not written, as the game could not start with it. The log says so once for each tool. A choice that Pyroshine wrote before stays while its tool is visible, because it goes with the same kind of files |

- A profile sees Valve's own tools (`proton_9`, `proton_experimental`, `steamlinuxruntime_sniper` and so on), which Steam
  installs itself; the ones in the layered `compatibilitytools.d` of the shared libraries; and the ones in
  `/usr/share/steam/compatibilitytools.d` and `/usr/local/share/steam/compatibilitytools.d`. It does not see one in
  a folder that `STEAM_EXTRA_COMPAT_TOOLS_PATHS` names, or behind a link that leads out of these folders. A tool's name is
  the one in its `compatibilitytool.vdf`, not that of its folder.
- The PC's default for all other games (the entry `0`) is not carried over, and neither is it written for single
  games. Steam uses it only where it has no choice of its own: a game with a Linux version stays on that, and one
  that Valve tested keeps Valve's version. A choice for one game counts for more than both, so it would make Steam
  replace the Linux files of shared games. A Windows game without a Linux version has the same files with every
  Proton, so nothing is downloaded again, but it may run with another Proton than on the PC.
- The file is changed only while no session runs in the profile, because Steam writes it when it ends. All else in it
  stays as it is. If either file cannot be read, for example because the PC's Steam is writing its own, nothing
  changes until the next sync, and the launch goes on.
- A profile whose Steam never ran has no such file, and the first start is when Steam would download the games. So
  Pyroshine makes one that has only the choices. If Steam does not take it over, so that none of them is left, they are written
  once more to the file that Steam made.

`profiles/layer.rs` changes the layers on the disk. It knows the kernel's marks: whiteouts
(character device 0:0) for what was deleted, and the attributes `user.overlay.opaque` for a
folder that hides the shared one and `user.overlay.origin` for a file that began as a copy.

### What a profile costs

| Part | Space |
| --- | --- |
| Steam itself | About 3 GB |
| Each Steam runtime that its games use | About 0.7 GB. At every start Steam's runtime links its own files into a new folder, and a link in a layer first copies the file. The sync leaves tools alone, because the next start would copy them again |
| Each Windows game that it plays | Its Proton prefix, often some hundred MB to 2 GB |
| A game that its own Steam updated first | The changed files, until the shared library has the update too |

On btrfs and XFS these copies share their space with the original.

### When a shared game changes while a profile is on

A profile that is on keeps its mount, so it sees some old and some new files of a game that the
host's Steam updates. `ProfileUpkeep` watches the manifests. The operator gets the problem
`shared_game_changed`, and a client that resumes gets it as a
[warning](CLIENT_INTEGRATION.md#settings-the-operator-makes-for-one-client). The next launch has
the new files.

### Limits

- A person can only start games that their own Steam account owns or gets through Steam Families.
- File systems that are mounted inside `common` do not show through the layer, and a link out of
  the library leads nowhere in the short view, unless `extra_folders` has its target.
- With the whole view, a profile sees the changes of all profiles if `layers_dir` is outside of the host's home folder.
  In the short view they are covered (`LaunchFolders::covered`), with Pyroshine's data folder, wherever an extra folder
  has them: who may write there could leave a program for another person.
- Steam cannot rename a shared game's folder with one system call.

## Files that a profile wrote

A program in a profile can put anything into the profile's home folder and its folders for shared
libraries: links to other files of the PC, pipes, files and nested folders without an end, manifests that name
folders elsewhere. Code outside of the sandbox that reads or changes these files goes by
`untrusted.rs`:

- `Folder` opens the home or the layers, which no program in the profile can replace, and goes from
  there name by name without following links. A path is never handed to the kernel as a whole.
- `bwrap` takes paths. So a launch makes the profile's own folders through `Folder`, too, below the folders in
  `LaunchFolders::own_roots`, and fails if one of them is a link or below one. The error names the folder.
- Only regular files are read, opened without waiting, and up to a limit. A file that is
  something else or longer is skipped, with a line in the log.
- Steam's files are read with the parsers in `profiles/steam_files.rs`, which end on any input.
  A manifest may only name a folder below `common`.
- The application list may follow one link that a sync refuses: a library's `steamapps`, or Steam's
  `userdata`, on another disk. It leads to where it leads in the profile, never to the host's
  home, and only to what the profile sees.

## The registry

`profiles.rs` owns the records and the files. `Profiles::open` is cheap and needs the persistent
state and the checked configuration.

| Function | Use |
| --- | --- |
| `record(id)` | The settings a launch goes by, whether the profile exists or not |
| `get(id)`, `list()` | The profiles that exist |
| `home(id)`, `layers(id)`, `sync_record(id)` | Its paths |
| `check_client_settings(new, current)` | Whether every profile that the new settings name anew exists |
| `set_clients(id, clients)` | Assign a profile, or with `@host` the Main profile, to these clients and no others |
| `create`, `change`, `restore` | Write a record. Only the management interface changes profiles |
| `reset`, `remove` | Take files out of the way; see below |
| `begin_copy`, `copy_space` | [Copy](#copy) a profile, and the space that takes |
| `measure(id, cancelled)` | The space of the home and of the games in it |

`ProfileUpkeep` (`profiles/upkeep.rs`) has the registry's other half. `prepare(id)` is what a
launch calls: it empties the profile if that is due, syncs it and returns the view, folders and layers for its
`LaunchSpec`. Its task in the background syncs and cleans while no session runs. Whoever changes
the files of a profile waits for its turn (`Turns`), and slow work in the background gives way to
a launch, a reset or a delete.

`ClientManager::change_settings` changes single client settings, for example `profile` when a
client switches, without overwriting another change.

## Reset and delete

| | Deletes | Keeps |
| --- | --- | --- |
| Reset | Everything in the home folder and the layers except the games: sign-ins, settings, saves, Proton prefixes, shader caches, and the profile's own files in the folders of shared games that it has, or had, as it was given them | Everything else in `steamapps/common` of every Steam library of the profile, the `appmanifest_*.acf` files and the record. The custom Proton versions that are the profile's own |
| Reset with the games | The home folder's content, the layers and `shared.toml` | The record |
| Delete | All files and the record | The shared libraries, which no profile can change |

- Both are refused while a session runs in the profile or a session is still stopping. They hold
  the authorization gate from that check until the files are out of the way, so no client's launch falls
  between.
- A folder is first renamed to `.pyroshine-removed-…` beside itself, which is instant, and then
  deleted in the background. What a restart interrupts is deleted at the next start.
- The folders in which something was renamed are synced before the state changes (`Removed::sync`), as in a
  [copy](#copy). Otherwise a power cut could bring the files back in a profile that counts as emptied, or in one
  without a record. If a sync fails, so does the reset or delete, and the state stays as it was.
- Deleting is refused while the configuration names the profile, because the next launch would
  make it again, and while a client is assigned to it, unless the caller asks to take it from them. One that
  had no other [has the Main profile](#the-profiles-of-a-client) then.
- A game stays whether or not a manifest names it, and whether that manifest can be read: Steam may be
  writing it, or it is damaged. `shared.toml` records which folders are shared games' (`folders`),
  also those of games that left the profile while saves are in them. The sizes on the page follow
  the same rule.
- Additional Steam libraries in the home are known only from Steam's list, `libraryfolders.vdf`. If that list is damaged,
  or it or anything else that tells which games to keep cannot be read, a reset without the games is refused with
  `conflict` before it changes anything, and the error names the file (`Games::unread`). A list that is not there means that there are no others. A
  reset with the games needs none of this. For the same reason, an old `.pyroshine-emptied-…` folder stays while nobody can say what is in it.
- Links are never followed. A home folder that is a link itself is refused.
- A link in the place of `<layers_dir>/<id>/` or its `layers`, which a program that sees the
  whole disk could make, is refused by everything that works on these folders. Deleting the profile removes the link
  itself, and nothing that it leads to. Such a program runs while another profile is reset, so a check alone is not enough: a reset or
  delete opens `<layers_dir>/<id>/` once, and renames and deletes only by names in the opened folder (`files::Spot`).
- Until everything that a reset keeps is in its new place, the old folder is called
  `.pyroshine-emptied-…`. If something cannot be moved, the others are, and the error names that folder. While a
  game to keep is in it, only a reset with the games, or deleting the profile, takes it away; without one, also the next
  reset that works and the next start of the server. A reset with the games never needs such a folder.
- A reset that left something behind says so in its answer: an error that begins with "This is done, but", with the
  files and what removes them, and the event `profile_files_left`. The start of the server sends that event, too.
- The start does not wait for the look at such leftovers. It runs in the background with the turn, because how
  many files there are is up to the profiles.
- Names of the form `.pyroshine-removed-<id>-<32 digits>` are only for this. What has one beside the homes is deleted.
- What an administrator mounted into a folder of a profile is neither changed nor deleted. It stays in the old folder.
- What a reset without the games keeps, it keeps as it is: games, Proton versions and runtimes that the profile
  installed or updated itself, with everything in their folders. A program in the profile decides that, because it can
  change the manifests: it can also make a shared game, or a shared Proton, one that the profile updated, with files of its own.
  These run when the next person starts the game. So a profile that goes to somebody else is reset with the games.
- A program can take away its own rights to a folder, so that the games in it seem not to be there. A reset
  takes them back on its way to the games, and a new home folder always has the mode 0700.
- On btrfs a program can make a read-only subvolume in its home. A reset or delete makes it writable and deletes
  it. If nobody may read it either, that takes an administrator (`btrfs subvolume delete`): it leaves the profile, or
  gets the name `.pyroshine-removed-…` if it is in the place of a shared game, and stays on the disk with a line in the
  log. In the second case the answer of the reset names it.
- Nothing moves out of a btrfs subvolume. If a profile's `common` is one, a shared game's folder in it is deleted there.
  If its `steamapps` is one, a reset without the games cannot take them along and fails; the next one works without them.
- A reset without the games keeps at most 20,000 manifests of each library. Only names as Steam writes them count, so
  that an app has one, and of the manifests of one library at most 256 MiB are read.
- Nobody waits for a sync while holding the gate: a reset or delete first takes the turn to change
  profiles' files, and gives up if the gate is not free soon after.

## Emptied after each use

A profile with `empties_itself` is for visitors. After a session in it has ended, `ProfileUpkeep`
calls the same `Profiles::reset` as **Reset** with the games: everything goes but the record. There is no second
way to empty a profile. The games go too because a visitor can leave a program in the folder of any game that
stays, and it would run for the next one. The shared games cost nothing to bring back: the next sync lists them again.

- It needs the short view, and `checked` refuses the whole one: no reset reaches what a program left elsewhere on
  the PC. A record that says otherwise is read as the short view. What a visitor writes to `[profiles]
  extra_folders` with write access stays, too.
- A launch in it writes `to_empty` to its record right before the application starts, and the reset takes
  that away. If it cannot be written, the launch is refused. The mark is in the state file, which no program in a profile sees. It outlasts a server that is
  stopped, crashes or loses its power: the next one empties the profile when it starts.
- The profile is emptied while the session manager is idle, which it is only once the application's sandbox
  is gone. A pause, a client that disconnects, resumes or is given another profile, and a session that
  continues are no end. The client's session has ended by then, so it waits for nothing.
- If another session starts too soon, the profile is emptied once that has ended, but at the latest before
  the next launch in it: `prepare` empties it first. A launch that comes while it is being emptied waits for
  the turn, as it does for a sync. Only the renames and their sync take that time; the old files are deleted in the background.
- If it cannot be emptied, the launch is refused (`profile_not_emptied`). Nobody gets the files of the one before.
- What is in the profile when the setting is turned on stays for its next session. A session that
  runs then is not counted. Turning it off takes `to_empty` away, so the files stay, those of a running
  session too.
- A launch that fails after the profile was prepared counts as a use.
- The registry tells `Management` (`ProfileUpkeep::emptied`), which sends an event: `profile_emptied` with the
  level `info`, or `profile_not_emptied`.

## Icons

A profile shows the first letter of its name on its color, a built-in icon on its color, or a picture that the
operator uploaded. `profiles/icons.rs` has all of it. Whoever shows one, a page or the stream, gets the same finished
256 x 256 PNG from the server: `Profiles::icon` returns it for an id, and nothing for the letter.

| In the record, `icon` | Meaning |
| --- | --- |
| Absent | The letter |
| A name such as `rocket` | A built-in icon of `profiles/icons/builtin.rs`, drawn for Pyroshine as 16 x 16 dots. Names never change |
| `picture:<SHA-256>` | An uploaded picture, stored as `profile-icons/<SHA-256>.png` beside the state file |

- The Main profile has no record. Its icon is `main_profile_icon` in `state.toml`, which an older version drops.
- A name that this version does not know stays in the record and shows the letter. So does a picture that is not there.
- An upload is not trusted. It is at most 8 MiB, and only PNG, JPEG and WebP by their content. The size of the
  picture is checked before it is decoded: at most 8192 pixels on a side, 40 million in all and 160 MB in memory, one
  upload at a time. Only a new PNG of the result is stored, and the upload itself never is.
- No program in a profile sees the state file or this folder. A stored file counts only if its content has the
  hash in its name, which the state file names, and links are not followed. So nothing that is written into the folder, or into the files of a
  profile, becomes an icon.
- A picture goes with the last profile that has it. A reset keeps it, and a copy has it too. One that was uploaded and not
  saved goes with a later upload or change after an hour, or at the next start; at most 16 of these are kept.
- A backup has the `icon` of each profile and of the Main profile, but no pictures.

`GET profiles/icons` lists the built-in ones, `POST profiles/icons` takes a file and returns the `icon` for it, `GET
profiles/icon?icon=&color=` is the PNG, and `POST profiles/main-icon` sets that of the Main profile. These are on
the web only. `icon` is also in `ProfileSettings`, so `ChangeProfile` sets it. The document has it, so an event
follows each change.

`profiles/icons/tests.rs` checks every limit, disguised, damaged and animated files, links, what a program in a
profile writes, and what a reset, copy or delete does. `management/web/tests.rs` compares the PNG of the
page with that of `Profiles::icon`.

## Copy

`profiles/copy.rs` makes a new profile from one that is not on. The copy is a profile like any other: its next
sync, launch, reset and delete know nothing of the original.

| Part of the original | In the copy |
| --- | --- |
| The record | The settings that this version knows, with a new name, id and `created_at`. The Profiles page also gives it the next free color |
| `to_empty` in the record | Never. While the original [is still to be emptied](#emptied-after-each-use) it is not copied, because the copy would keep the files of the last use |
| Client settings, `profile` entries of the configuration | Stay with the original. No client uses the copy |
| The home folder | Copied, the Steam sign-in included |
| `layers/<library>/` | Copied, with the kernel's marks: whiteouts and the attributes `user.overlay.*`. They speak of the shared library, which is the same one. Only `user.overlay.uuid`, which names one mount, stays with the original |
| `layers/changes.toml` | Copied. It has paths, sizes and times of shared files, and nothing of the profile |
| `layers/played` | Copied, if the sync after the last session has not run yet: the copy has the changes of that session, too, and its first sync records them |
| `shared.toml` | Copied. Its `state` includes the paths of the profile's folders, so the copy's first sync looks at everything once |
| `layers/work/`, `.pyroshine-work` | Not copied. Only the kernel uses them, and each launch makes them |
| Other files in `<layers_dir>/<id>/` | Not copied, as they are not the profile's |
| Sizes, history, covers | Made for the copy, by its own id |

- With `reset` only what a reset of the original would keep is copied (`ProfileFolders::games`). Nothing has to
  be taken out of the copy. The folders above the games are new ones with mode 0700, because a program may have made the
  old ones unusable. If one of them cannot be read, `games_left_out` says that games may be missing.
- Files keep their content, permissions, times, `user.*` attributes, holes and, within the home and
  within the layers, their hard links. They belong to the account that runs Pyroshine. Other attributes, such as access control
  lists, are not copied.
- What an earlier reset could only rename (`files::is_set_aside`) is not copied.
- Links are copied as links. Pipes, sockets, devices, files that nobody may read, and what is more than
  128 folders deep or has a path of 4096 bytes are left out and counted (`left_out`).
- `FICLONE` lets both share a file's space, on btrfs and XFS for example. btrfs does that only if both files are
  written in place (`chattr +C`) or neither is, so the new one gets the flag of the old one. Where it fails, the
  content is copied. Which of them it will be is tried with files without a name in the original's folder and beside the copy's.
  `copy_bytes` in the sizes is what the parts without shared space take, at most.
- That says nothing for certain about each file, and a program in the profile can make files that take
  much more space again. So whatever was expected, each step first compares what it writes with the free
  space (`Disk::check`), counting what the copy wrote and the disk does not show yet. The home and the layers each go by their own
  disk; what is written counts for both if these are one, by its device or, for the subvolumes of btrfs, by the file system's ID. 1 GiB and 20,000 files stay free. Otherwise
  the copy ends with an error, and its files go.

A copy only reads the original, and takes long. So it holds the turn and the authorization gate only
while it is registered (`Turns::copy`), and then:

| Who needs the original, or the disk | What happens |
| --- | --- |
| A launch in the original | The copy stops at once and is taken back. A player does not wait for minutes, and changes of a session would be half in the copy |
| Any other session | The copy waits until it is over, so that it does not disturb a game |
| The upkeep of the original, emptying it included | It comes after the copy |
| A reset or delete of the original | Refused with `conflict` until the copy is over or stopped |
| Another copy | Refused with `conflict`: one at a time |

A copy is in no list before it is complete. It is made in `.pyroshine-copying-…` beside the home
folders and in `<layers_dir>`: whatever interrupts it, the next start deletes what has such a name directly in these
two folders. No other code may do that, or take it for the leftovers of a profile, and nothing of a profile's
(`.pyroshine-removed-<id>-…`, `.pyroshine-emptied-<id>-…`) is deleted by this. If a copy already runs when the start comes to it,
the leftovers wait for the next one. The complete one becomes a profile in four steps:

1. Its home folder is renamed to `.pyroshine-copied-<id>`.
2. Its other files are renamed to `<layers_dir>/<id>/`.
3. Its record is written.
4. The home folder gets its place.

Before step 1, everything in the copy is synced: each file by itself, with its data and metadata, and each folder with the
names in it (`Copier::sync_later`). A file that shares its space is synced too, because only its metadata says which space that is.
`syncfs` would wait for whatever else is written to the same disk, such as a game's download. The files are synced in groups and by several threads at once,
which the file system answers with one write of its journal. A launch in the original waits for one such group at most.

Another profile that sees the whole disk sees `<layers_dir>`, and its programs run while a copy waits for
their session. So the copy works with opened folders, never by a path again. Steps 1 and 2 rename a folder only while it
is the opened one, by device and inode, and look again afterwards. Folders that go are renamed and deleted themselves,
not what a link in their place leads to.

The next start goes on after an interruption: with a record it does step 4, and without one it deletes
the files of steps 1 and 2 (`settle_copies`). In `<layers_dir>/<id>/` these are only `layers` and `shared.toml`, and the folder if nothing else is
in it: `layers_dir` may be another folder by then, and have somebody's folder with that name. That happens before anything else works with the profiles, as a sync
would make a new home in that place; only the deleting is done in the background. Only `profiles/` is asked, which no profile sees.

## Configuration

[`[profiles]`](CONFIGURATION.md#profiles) holds what all profiles share: `shared_libraries`,
`extra_folders` and `layers_dir`. `ProfilesConfig::library_folders`, `extra_folders` and
`layers_dir` return them expanded and checked. A `layers_dir` in the folder of the home folders is refused, also
through a link: a profile's layers would be in a home that its programs can write to.

## Management contract

The documents are in `moonshine-management/src/dto.rs`, the operations in
`management/profiles.rs`. See [management architecture](MANAGEMENT_ARCHITECTURE.md) for what both
transports have in common.

| D-Bus | HTTP (`/api/v1/`) | Document |
| --- | --- | --- |
| `GetProfiles` | `GET profiles` | `ProfilesSnapshot` |
| `CreateProfile(profile)` | `POST profiles` with `NewProfile` | returns `Profile` |
| `ChangeProfile(id, settings)` | `POST profiles/change` `{id, settings}` with `ProfileSettings` | returns `Profile` |
| `SetProfileClients(id, clients)` | `POST profiles/clients` `{id, clients}` | —; the fingerprints of all clients that are to have it. `@host` is the Main profile |
| `AllowDesktopMode(fingerprint, allowed)` | `POST clients/desktop-mode` `{fingerprint, allowed}` | — |
| `ResetProfile(id, remove_games)` | `POST profiles/reset` `{id, remove_games}` | — |
| `DeleteProfile(id, clear_clients)` | `POST profiles/delete` `{id, clear_clients}` | — |
| `CopyProfile(id, name, reset)` | `POST profiles/copy` `{id, name, reset}` | —; `ProfilesSnapshot::copy` tells how it goes |
| `CancelProfileCopy` | `POST profiles/copy/cancel` | —; without a copy that runs, forgets how the last one ended |
| `GetSharedGames` | `GET profiles/games` | `SharedGamesSnapshot` |
| — | `GET profiles/played` | `PlayTimesSnapshot` |
| — | `POST profiles/pin` `{id, pin}` | —; four digits, or `null` for none, and never left out. `@host` is the Main profile. See [the PIN of a profile](#the-pin-of-a-profile) |
| `ProfilesChanged` | event `profiles`; also `profiles` in the overview | `ProfilesSnapshot` |

| Error | When |
| --- | --- |
| `invalid` | An unusable name, color or list; a client setting that names an unknown profile; a client with more than 32 profiles; what is no fingerprint; a PIN that is not four digits, or one for the Main profile while there is no other profile |
| `not_found` | No such profile, or no such paired client. Then nothing has changed |
| `conflict` | The name is taken; a session, a client, the configuration or a copy uses the profile; a profile to copy is still to be emptied; its home folder is a link; another copy runs |

`Profile::has_pin` and `MainProfile::has_pin` say that a PIN is set, and no document has the PIN or what is stored
of it. Like the icons, the PIN is set on the web only.

`Profile::clients` lists the clients that are assigned to a profile; `current` marks those that used it last.
`ProfilesSnapshot::main_profile` has the same for the Main profile and is absent while there is no other. Its list
includes the clients that are assigned to nothing, marked `by_default`. They are not part of what
`SetProfileClients("@host", …)` sets: leaving one out keeps it as it is, and naming it assigns it for good, so
that its next profile does not take the place of the Main profile. The two operations change nothing else of a client, unlike
`SetClientSettings`, which writes all its settings. Both are followed by `ClientsChanged`, where
`PairedClient::settings` has `profile_choices` and `desktop_mode`, and by `ProfilesChanged` if that is another document
then. They apply from the client's next request; a session that runs goes on.

Sizes are measured off the request path: asking for the profiles starts it when they are missing
or older than ten minutes, and `ProfilesChanged` brings them. Reading the attributes of every file
would disturb a game, so nothing is measured while a session runs. Whether this PC can layer
folders is tried then too, only if a profile has shared games: once if it works, and at most
every 30 seconds while it does not. `shared_games_unavailable` then has the reason for the
administrator; the log has the technical one. The health check reports the same as **Shared games**.

The running session (`SessionDetails::profile`) and the session history
(`HistoryEntry::profile`) name the profile by id and by the name it had then. While the player
[chooses](#the-selection-in-the-stream), and until the application runs, `SessionDetails::choosing_profile` is true. A settings backup
holds the records but no profile's files. Before a restore, its plan names the profiles that begin to empty themselves although they
have files, or may have some (`emptied_profiles`), and the clients that get other profiles, or get or lose Desktop Mode (`reassigned_clients`). The page
shows both as warnings.

`GET profiles/played` adds up the [play times](MANAGEMENT_ARCHITECTURE.md#play-times) of the
profiles that exist, up to now. Like the rest of the history it is not on D-Bus. A profile that is made
again under the id of a deleted one starts at nothing: deleting a profile takes its play times out
of the history, and sessions from before the profile was created do not count. A reset keeps them.

A support bundle shows ids and names as
`<profile-N>` and `<profile-name-N>`.

## Validation

- `profiles/tests.rs` and `profiles/files.rs`: ids, records, unknown names, every refusal, what a
  reset keeps, damaged lists of libraries, links, also ones that appear at every step of a reset or delete, sizes, and that an install without profiles has and writes nothing.
- `state.rs` and `clients/settings.rs`: a state file from before profiles keeps its meaning and
  its bytes; both names of the profile are read.
- `profiles/tests.rs`, `profiles/upkeep.rs`: a profile that empties itself is emptied after an ended
  session, a restart and before a launch, not during a session; a launch waits; what a program leaves to
  prevent it. The ignored test does it on real layers. Neither emptying nor deleting changes the state before
  the renames are synced; that a file system keeps them after a real power cut is not tested.
- `state/profile_copy.rs`: a state file as older versions leave it gives back everything; the
  deleted and the revoked stay gone; without profiles there is no copy and no mark. A full disk or another
  failed write loses no records and brings no failed change back.
- `dto.rs` and `clients/settings.rs`: every form in which a client's profiles were ever stored, damaged ones too, and
  that none gives a client more than it had.
- `webserver/client_list_tests.rs`: the lists of a client without settings byte for byte, and those of one and of several
  profiles, in `/applist` and the native library alike; where a launch may go; who may touch which session.
- `profile_choice/`: every size and up to 33 profiles, names of every kind, icons, input, the time limit.
  `lifecycle_tests::choosing`: the start after the choice, failures, a stop at every moment, a client that leaves.
  `xwayland_tests::the_selection_of_a_profile_…`: the real window in the compositor, with input, another
  size, HDR and an application's window over it.
- `profiles/pin.rs`, `profiles/tests.rs`: what a PIN is, that it is stored unreadable, damaged values, the count of
  wrong tries and what forgets it, the Main profile's PIN with and without other profiles.
  `profile_choice.rs` and `screen.rs`: every digit's button, the triggers, the pad at every size with every input,
  the wait. `webserver/client_list_tests.rs`: when a launch asks, and that nothing starts without the PIN whatever the
  window sends; who may go on with a session behind a PIN and who may end it, through every request.
  `session/manager/tests.rs`: the same for a browser. `management/web/tests.rs`: the operation, and that no answer,
  state file line or backup has the PIN.
- By hand or in the end-to-end harness: the selection with a real client and a controller, with and without a PIN.
- `app_scanner/profile_tests.rs`, `app_scanner/service_tests.rs`: which games a profile has, links and
  paths in its home, IDs across profiles and restarts.
- `management/web/tests.rs` and `management/dbus_tests.rs`: every operation over both transports,
  a running session's profile, backups with and without profiles.
- `management/history/play.rs` and `management/history.rs`: what counts as play and in which period, the
  bounds, a running session, a deleted profile, and that a history without profiles is stored as before.
- `web/src/api/profiles.fixture.json` is a document as the server sends it, for the web
  interface's tests; `the_ui_fixture_is_a_valid_document` checks it.
- `profiles/sync_tests.rs`: every rule of the sync, and that a second one writes nothing. The
  ignored tests do on real layers what Steam and games do: change, delete, replace, rename and
  link shared files, and remove a game and install it again. After each step, the shared library must be
  as before.
- `profiles/compat_tools_tests.rs`: reading and changing Steam's choices of a Proton version, damaged and hostile files
  too; whose choice wins; the default; tools that a profile does not see.
- `profiles/upkeep.rs`: a profile from before 0.27 starts as it always did, and nothing is written
  for it; a new id is recorded with `created_at`.
- `profiles/copy_tests.rs`: that a copy is the same and never leaves its folder, with and without
  shared space; stopped at every moment and interrupted between the four steps; that everything in it was synced, though not what a real power cut leaves; its folders replaced by links at
  every moment; the free space; who comes first. The ignored
  test does it with a played shared game on real layers, and that both go on alike through an update,
  a reset and a delete. `TMPDIR` chooses the file system.
- By hand, with a signed-in Steam: whether Steam in a copy is still signed in.
- By hand, with a signed-in Steam: shared games show as installed, start, and can be updated and
  removed in the profile.
- By hand, with a signed-in Steam: force a Proton version in the PC's Steam for a shared game that has a Linux
  version, and start Steam in a new profile. The game's properties there must show the same version, and no
  download may start.
- By hand, with a signed-in Steam: reset a profile that installed a game. Steam must ask for the
  sign-in again and then show the game as installed.
