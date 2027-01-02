# Web interface and tray

Pyroshine manages itself through a web page that the server serves. The page
is the same on a desktop and on a headless host, and the host needs no
browser, desktop environment or Node.js to serve it. Closing the page never
affects the server or a stream. On a desktop, a tray icon shows the server's
state and opens the page.

[Install and start the server](../README.md#quick-start) first.

## Open it

| Where you are | How |
| --- | --- |
| At the host's desktop | Select **Pyroshine** in the application menu, or click the tray icon. Both open your default browser. |
| At the host, any browser | Open <http://127.0.0.1:47990/>. |
| Another computer | [Sign in over SSH](#sign-in-over-ssh). |
| A phone or tablet | Use a VPN to the host and [listen on another address](#access-from-another-device). |

`pyroshine web url` prints the address. The address and port are set in
[`[management]`](CONFIGURATION.md#management).

The page has seven sections in its menu: **Home** (the stream and the host at a
glance), **Play**, **Clients**, **Profiles**, **Applications**, **Settings** (with
**Updates** and **Maintenance** tabs) and **Logs** (with **Diagnostics** and
**Session history** tabs). It follows the device's light or dark appearance;
the button at the top chooses one. On a phone or tablet the menu is a bar at the
bottom, and you can [add the page to the home screen](#add-it-to-a-phones-home-screen).

## Stream details

On **Home**, open the **Video** details of the active stream. Just below
**Dynamic range**, **Auto HDR** shows the processing used on the latest
transmitted HDR content: **Active · Vulkan ITM**, **Active · NVIDIA TrueHDR**
or **Inactive**. The row appears once HDR content is sent and disappears
when the video returns to SDR.

## Sign in

The first time, you choose an administrator password using a setup code that
only the streaming user can get.

1. On the host, as the streaming user (not with sudo), run:

   ```sh
   pyroshine web setup
   ```

   It prints the address and a code that is valid for 15 minutes. Portable
   installs run `/opt/pyroshine/bin/pyroshine web setup`; NixOS runs
   `moonshine web setup`.
2. Open the address, enter the code and choose a password (at least 8
   characters). You are signed in and see **Home**.

Afterwards, sign in with the password. A browser stays signed in for up to 30
days, or 7 days without use.

| Task | How |
| --- | --- |
| Forgot the password | Run `pyroshine web setup --reset` on the host and use the new code. Every browser is signed out. |
| Change the password | **Settings → Maintenance → Administrator password**. Other browsers are signed out. |
| See or end sign-ins | **Settings → Maintenance → Signed-in browsers**, then **Sign out** on one. |

Being on the host grants nothing by itself: other users and programs there
need the password too, and a paired Moonlight client has no access to this
page. See [web management security](SECURITY_ADMINISTRATION.md#web-management).

### Sign in over SSH

The page listens on `127.0.0.1` only, so another computer reaches it through
an SSH tunnel. This is the usual way to manage a headless host.

1. On the host (or in an SSH session), as the streaming user, run
   `pyroshine web setup` if you have not set a password yet.
2. On your own computer, open the tunnel and leave it running:

   ```sh
   ssh -N -L 47990:127.0.0.1:47990 user@host
   ```

3. On your own computer, open <http://127.0.0.1:47990/> and enter the code
   and a new password, or sign in.

| Problem | Check |
| --- | --- |
| Connection refused | The service runs (`systemctl status "pyroshine@$USER"`), its log shows **Web management interface available**, and the tunnel is still open. |
| **Play** cannot connect to `127.0.0.1` | The tunnel carries the page but not the stream. See **Play from another device** under [play in the browser](#play-in-the-browser). |
| **Open Pyroshine through its own address** | The browser used another host name. Use `127.0.0.1`, or add the name to [`allowed_hosts`](CONFIGURATION.md#management). |
| Sign-in refused or **Too many failed attempts** | Wait for the delay shown, or reset the password with `pyroshine web setup --reset`. |
| `pyroshine web setup` cannot reach Pyroshine | Run it as the streaming user, without sudo. Headless management uses the service runtime. |

## Access from another device

An SSH tunnel is the safest choice: the page stays on `127.0.0.1` and SSH
encrypts and authenticates the connection. Everything but
[**Play**](#play-in-the-browser) works through it. To open the page directly
over a VPN or trusted LAN instead, make it listen on another address. HTTPS is
then required:

```toml
[management]
address = "0.0.0.0"
tls = true
# Optional: names browsers use, besides IP addresses and localhost.
allowed_hosts = ["streambox.lan"]
```

Restart the service. By default HTTPS uses Pyroshine's own self-signed
certificate, which browsers warn about until you accept it; set `certificate`
and `private_key` to use one your devices trust. Allow TCP 47990 (and UDP
47990 to [play in the browser](#play-in-the-browser)) only from your trusted
network, and never forward them from the internet.

### Add it to a phone's home screen

Open the page on the phone or tablet as above, then:

- **iPhone and iPad (Safari):** **Share → Add to Home Screen**.
- **Android (Chrome):** menu **⋮ → Add to home screen** or **Install app**.

It gets Pyroshine's icon and opens without the browser's address bar. Android
does this only when the phone trusts the page's certificate; with the
self-signed one the icon opens the page in the browser, where a stream can still
use the full screen. If you added the page before an update of its icon, remove
it from the home screen and add it again.

## Pair a client

1. In Nightjar or Moonlight, select the host and start pairing. The client
   shows a PIN. If the host is not listed, add its LAN or VPN address.
2. Open **Clients**. The request appears at once; the tray's **Pairing
   request** notification opens it directly.
3. Check that the request comes from your device. Enter its PIN, choose a
   **Device type** icon and the client **Family**, and select **Pair**. You can
   also name the device. Select **Reject** for requests you did not start.

Pairing worked when **Client paired** appears, the device is listed under
**Paired clients**, and the client shows the host's applications.

A PIN belongs to one request. When the client sends a new request, enter its
new PIN. A failed or expired pairing needs a fresh request from the client.

### Pair without a PIN

Nightjar can pair from a code that this PC shows:

1. Open **Clients**, choose a **Device type** icon and select **Show code**.
   Pairing with the code sets the client family to **Nightjar**.
2. On a phone or tablet, open **Add PC → Scan QR code** in Nightjar and scan it.
   On a computer, select **Copy link** here and paste it in **Add PC**.

The code works once, for three minutes. Whoever has it can pair, so do not post
it anywhere. Moonlight needs the PIN.

### Approve from another device

A paired device can let a new one in, for example a TV far from this PC:

1. Under **Clients → Permissions**, turn on **Approve new devices** for the
   device you trust with it.
2. Start pairing on the new device. Nightjar on the trusted device shows that it
   wants to pair.
3. Select that, check the address and enter the PIN that the new device shows.

The new device gets no more permissions than the one that let it in.

### Pair from a terminal

Use this when you cannot reach the web interface, or prefer a terminal.

1. On the host, as the streaming user (not with sudo), run:

   ```sh
   pyroshine pair
   ```

   Over SSH, sign in as that user, or run `ssh -t user@host 'pyroshine pair'`.
   Portable installs run `/opt/pyroshine/bin/pyroshine pair`; NixOS runs
   `moonshine pair`.
2. Start pairing in Nightjar or Moonlight. The command waits up to five
   minutes for a request.
3. Check the requester's address and certificate fingerprint. If there are
   several requests, choose yours. Confirm, then enter the PIN shown by the
   client.

Pairing worked when the command prints **Device paired** and the client shows
the host's applications. `pyroshine pair --name "Living room"` names the
device. Run the command as the streaming user; it discovers the server's private
management bus without a desktop login. A wrong PIN, an expired or replaced
request, or a server restart needs a new attempt.

## Manage clients

In **Clients**, the pencil renames a device. **Revoke** removes its trust at
once, so it must pair again, and ends the running session if that client owns
it. Other clients and their sessions are not affected. Pairing times are shown
for newer pairings; last-connection times cover the current server run.

**Permissions** decides what one client may do. A new client may do everything
except make this PC sleep, restart or shut down, approve other devices, run PC
commands, or use the clipboard.
Turn off:

- **Start applications** for a device that should only return to its own game;
- **Use other devices' sessions** so that it cannot end, replace or take over
  what another device is playing;
- **Keyboard**, **Mouse, touch and pen**, **Controllers** or **Microphone** to
  ignore that input.

Turn on **Sleep, restart and shut down** for a device that may [turn this PC
off](TIPS.md#turn-the-pc-off-from-a-device), **Approve new devices** for one that
may [let others in](#approve-from-another-device), **Run PC commands** for one that
may [run the commands you named](TIPS.md#run-commands-on-the-pc-from-a-device), and
**Clipboard** for one that may [copy and paste](TIPS.md#copy-and-paste-between-a-device-and-a-game).

Each switch is saved at once and applies to a running stream. The device shows
"Another device is using this PC" or "This device may not start applications on
this PC" when it is refused. See
[client permissions](SECURITY_ADMINISTRATION.md#client-permissions).

Select the icon beside a client's name to choose **PC**, **Smartphone**,
**Tablet**, **Console**, **TV** or **Generic**. **Family** and **Compatibility**
appear below the name when explicitly selected. During a session, **Active profile**
appears below the pairing and last-seen details for that client. Open **Settings**
to change stream preferences, such as night mode on the TV or a lower bitrate on
the tablet.

| Setting | What it does |
| --- | --- |
| **Cursor in video** | If the cursor is missing, turn this on and start or resume a Game Mode stream. The pointer travels with the video and Nightjar's Automatic mouse mode becomes unavailable |
| **Apple GameController Share and Options workaround** | Turn it on and start or resume a stream if your [PlayStation controller's Share or Options button](NATIVE_CONTROLLERS.md#playstation-options-at-connection) misbehaves |
| **Highest bitrate** | The device never gets more, whatever it asks for. PyroWave needs a high bitrate, so leave this empty for a device that uses it |
| **Adapt the bitrate to the network** | For Nightjar: lowers the bitrate while the connection cannot keep up |
| **Night mode**, **Headphone surround** | How the device starts to listen. What you switch in Nightjar's in-stream menu comes first until Pyroshine restarts |
| **Frame limit** | For games this device starts. A game's own limit comes first |

**PC default** follows [the configuration](CONFIGURATION.md). A change is saved at once
and applies the next time the device connects; the frame limit applies to the next game it
starts.

Once there are [profiles](#profiles), each device also shows which ones it has. You change that on the
**Profiles** page.

For certificate details and revoking from a terminal, see
[security administration](SECURITY_ADMINISTRATION.md#revoke-a-client).

### Set the client, HDR and Auto HDR of a device

These settings apply in Game Mode, from the next time the device starts or resumes a stream.

1. Under **Clients → Paired clients**, find the device and open **Settings**.
2. Choose the client it uses as **Family**. With **Automatic**, Pyroshine only shows what the client
   says about itself.
3. Leave **Compatibility** on **Automatic**. If you chose **Moonlight macOS Enhanced**, **Moonlight V+
   for PC** or **VoidLink** as the family, it acts like **Foundation Sunshine**, a host that these
   clients have extras for. Choose **Standard** to turn the extras off if they cause trouble.
4. Leave **HDR display luminance** on **Automatic** to use what the device reports about its display.
   If it reports nothing or something wrong, choose **Manual** and enter the minimum, the peak and the
   maximum average in nits. They are saved together once all three are valid and you leave the fields
   or press Enter.
5. Choose whether this device gets [Auto HDR](CONFIGURATION.md#auto-hdr-for-a-game-mode-application),
   which expands SDR games to HDR. **Auto HDR permission → Block SDR expansion** turns it off for this
   device, whatever the game is set to. With **Follow application setting** you can change the peak,
   SDR white, middle gray, intensity, contrast and saturation for this device. An empty field keeps the
   value of the application or the PC.
6. Start or resume a stream from the device. **Active profile**, below its name, shows the family,
   compatibility and display brightness that the stream uses.

Renaming a device keeps these settings. Revoking it removes them.

For a screen with a variable refresh rate, Pyroshine can capture each picture when the game shows it.
Clients that support this ask for it, and **Moonlight V+ for PC** gets it when you choose it as the
family. To turn it off for every device, open **Settings → Video**, show the advanced settings, set
**VRR capture** to **Off** under **Capture and encoding**, save and restart Pyroshine. See the
[configuration reference](CONFIGURATION.md#compositor).

## Profiles

A profile is a separate Steam on this PC for one person, with its own sign-in and
saves. It can play the games that are installed on this PC, without storing them again. You do not need
one: without a profile, everything runs in the PC's own account. Once you create one, the page calls
that account the **Main profile**. Every device keeps it until you give the device another profile.

### Create a profile

1. Open **Profiles** and select **New profile**.
2. Enter a name, usually the person's, and choose a color and an [icon](#give-a-profile-an-icon).
3. Choose its **Shared games**:

   | Choice | What the person gets |
   | --- | --- |
   | **All installed games** | Every Steam game installed on this PC, also the ones you install later |
   | **Only the games I choose** | The games you tick |
   | **None** | No games at first. The person installs their own, which take their own space |

4. Select **Create profile**. It appears as a card.
5. Select **Choose devices** on the card, tick the person's device and select **Save**. See [choose the
   devices of a profile](#choose-the-devices-of-a-profile).
6. Start **Steam** from that device. The first start downloads Steam's own files. The
   person signs in to their own Steam account in the stream, once.

It worked when Steam shows that person's account with the shared games as installed. The PC's own
Steam can stay open on the desktop meanwhile.

### Choose the devices of a profile

1. In **Profiles**, select **Choose devices** on the profile's card.
2. Tick the devices that get it, and clear the ones that lose it.
3. Read the notes that appear below a device. They say what it gets or loses besides this profile.
4. Select **Save**. It applies when the device asks for its list of games the next time.

What a device sees follows from its profiles alone:

| The device has | It sees |
| --- | --- |
| The **Main profile** | The PC's own Steam games, its other applications and [Desktop Mode](#choose-who-sees-desktop-mode) |
| Another profile | The Steam games of that profile, and applications that the settings always run in it. Nothing else of the PC, for example on a child's tablet |
| Several profiles | What each of them has, and every game once |

- A device that you gave no profile has the Main profile. Its card lists such devices under **By default**.
- The first profile that you give a device takes the place of the Main profile. So the device no longer sees the PC's own
  Steam, its other applications and Desktop Mode. For both, tick **Keep the Main profile, too** in the note.
- A device that loses its last profile has the Main profile again, with everything in it. If it
  should not have that, give it another profile first.
- To take the Main profile from a device, give the device another profile.
- A device that you revoke loses its profiles. If it pairs again, it has the Main profile with Desktop Mode until you
  choose others. The page says so before you revoke it.

### Choose a profile when a game starts

A device that several people use, such as a TV, can have a profile for each of them. When a game starts,
the stream opens and may first show the device's profiles, each with its [icon](#give-a-profile-an-icon):

- If several of its profiles have the game, choose one, and the game starts in it. **Steam** itself
  is in all of them.
- If only one of them has the game, it starts there at once.
- If you leave the selection, the stream ends and nothing starts.
- If the game cannot start in that profile, the screen says so. Select **Choose again** to go back to the profiles. The
  reason is in Pyroshine's log.

| | Move | Choose | Leave |
| --- | --- | --- | --- |
| Controller | D-pad or left stick | **A** | **B** |
| Keyboard | Arrow keys | **Enter** or **Space** | **Escape** |
| Mouse or touch | | Click or tap the profile | Click or tap **Leave** |

The profile used last comes first. If nobody touches anything for 5 minutes, the stream ends; the screen counts
down the last minute. If the device disconnects, you have 10 seconds to come back to the selection. **Home** in
the web interface says **Choosing a profile** meanwhile.

Applications of the PC, Desktop Mode, and applications that the settings always run
in one profile start without a selection. So does a game that you continue. A profile with a
[PIN](#protect-a-profile-with-a-pin) still asks for it before an application starts in it.

### Protect a profile with a PIN

A PIN of four digits keeps the people of your household out of each other's profiles, for example on a TV that
has a profile for each of them.

1. In **Profiles**, select **Set PIN** on the profile's card.
2. Enter four digits. Tick **Show the PIN** to see them, and the controller buttons that type them.
3. Select **Set PIN**. The card now shows **PIN**.

From then on, whoever starts something in the profile sees a number pad in the stream first, also on a
device that has only this profile:

| | Type a digit | Take a digit back | Go back |
| --- | --- | --- | --- |
| Controller | Move with the D-pad or left stick and press **A**, or press the digit's own button | **B** | **B** when nothing is typed |
| Keyboard | The digit keys | **Backspace** | **Escape** |
| Mouse or touch | Click or tap the key | Click or tap **Delete** | Click or tap **Back** |

Each key of the pad shows the controller button that types its digit, so a PIN can be typed without moving
over the pad:

| Digit | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 0 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Xbox | X | Y | LB | RB | LT | RT | LS | RS | View | Menu |
| PlayStation | Square | Triangle | L1 | R1 | L2 | R2 | L3 | R3 | Create | Options |

The game starts with the fourth digit if the PIN is right. After five wrong PINs in a row, every further try has to
wait a minute; the screen counts it down.

- To change or remove the PIN, select **Change PIN** on the card. You do not need the old one: whoever can sign in
  to the web interface manages the PINs. So a forgotten PIN is no problem.
- The **Main profile** can have a PIN once there is another profile. Its PIN is not asked for
  [Desktop Mode](#choose-who-sees-desktop-mode), nor on the **Play** page of the web interface. It is removed
  when you delete the last other profile.
- A game that already runs is not asked for the PIN again when the device that started it comes back, or when
  another device of the profile continues it. End the session when you leave if that matters. No other device can
  continue it, also not one with the Main profile. Such a device can only end it, for example by starting something else.
- A copy of a profile has no PIN, and a [backup](#back-up-and-restore-the-settings) has none: set them again after
  a restore on a new PC.
- A PIN has only 10,000 possibilities. It stops family members, not somebody who has the device for days. To keep
  a device out of a profile for good, [take the profile from the device](#choose-the-devices-of-a-profile).

### Choose who sees Desktop Mode

If you use [Desktop Mode](DESKTOP_MODE.md), every device with the Main profile sees it. To keep it from one
of them, turn the device off under **Devices that see Desktop Mode**, at the end of the **Profiles** page. The same
switches are in **Settings → Desktop Mode**, also on a PC without profiles.

A device without the Main profile never sees Desktop Mode. A change is saved at once, and a stream that is running goes on.

### Share this PC's games with profiles

A profile can play the Steam games that are installed on this PC without storing them again,
on every Linux file system. A profile that you create has all of them unless you choose otherwise.

- Install and update games with the PC's own Steam, as always. A profile has the new games and
  versions with its next start. If its own Steam downloads an update first, the profile
  keeps its own copy of the changed files until the PC has the update too.
- Each person needs the games in their own Steam account, or through Steam Families.
- Saves, settings and Proton prefixes are each profile's own. Your own are not touched, and
  neither are the installed games: what a profile changes is kept in the profile.
- If you force a Proton version for a game in the PC's Steam, profiles use the same one from
  their next start, unless the player chose another one there. The Proton version for all other games is not
  passed on; each profile has its own.
- Some old games keep saves or settings in their own folder. An update on the PC leaves a
  profile's version of such a file alone, unless the update itself changes that file: then the
  update's file replaces it, as Steam does on any PC. The profile's version also
  stays when you take the game away from the profile, or remove it from the PC, and is there again when the game is back.
- Do not update a game on the PC while somebody plays it in a profile. If it happens, **Logs**
  says so, and Nightjar when it continues the session: end the session and start the game again.
- A new profile needs about 4 GB for Steam and its runtime, and up to 2 GB for each Windows
  game that is played in it.

`[profiles]` in the [configuration](CONFIGURATION.md#profiles) changes which libraries are shared.

### A profile for visitors

Tick **Empties itself after each use** when you create or change a profile. When a session in it has ended,
Pyroshine then does what **Reset** does when you also tick the games:

| Deleted | Kept |
| --- | --- |
| The Steam sign-in, all settings, all saves and the games it installed itself. Saves in Steam Cloud are there again wherever the person signs in | The profile's name, devices and settings. This PC's own games never change, and the shared ones are there for the next visitor |

- A break does not end a session: disconnecting, a lost connection or a paused game deletes nothing. Quitting
  the game in Nightjar or Moonlight and **End session** do, and so does **End the game after a disconnect**
  if you set it.
- The next visitor signs in to Steam again, and waits some minutes: Steam first downloads about 1 GB of its own
  files again.
- If the PC was turned off during a session, the profile is emptied when Pyroshine starts again.
- If you turn this on for a profile that somebody used, what is in it now goes after its next session. The page
  says how much that is and asks first.
- It works only for a profile that sees **Only its own files**, because what a visitor leaves elsewhere on the PC
  would stay. That includes folders that you add under **Settings → Profiles** with write access.

The bell at the top of the page says when a profile was emptied.

### Change, copy, reset or delete a profile

Each card shows the devices that have the profile, its shared games and the space it
takes. The space is measured while nothing streams.

Once a profile was played, its card also shows for how long in the last 7 and 30 days, and
its most played games. Time counts while a device streams and the game is not paused. It comes
from the [session history](#session-history), so there is none while that is off or after you
clear it, and with a history that is kept for less than 30 days the card shows fewer days.

The **Main profile** is the PC itself, so you can only choose its devices and its icon.

| Button | What it does |
| --- | --- |
| **Choose devices** | Which devices have it. See [choose the devices of a profile](#choose-the-devices-of-a-profile) |
| **Change** | Its name, color, [icon](#give-a-profile-an-icon) and shared games, and which files it sees: **Only its own files**, or **This PC's files too** for programs that need files from elsewhere on the PC. Applies the next time it starts |
| **Copy** | Makes a new profile with the same settings, games, sign-in and saves. See [copy a profile](#copy-a-profile) |
| **Reset** | Deletes its Steam sign-in, settings and saves. The profile, its devices and its play times stay. Unless you also tick the games, so do the games, Proton versions and runtimes that it installed or updated itself, with everything in their folders: a few old games' saves, but also anything else that was put there, which runs when the next person starts them. Tick the games when the profile goes to somebody else. The person signs in again |
| **Delete** | Deletes the profile with everything in it. A device that has no other profile gets the Main profile, with the PC's own Steam, its other applications and Desktop Mode. The page names these devices first |

Reset and delete cannot be undone, and only saves in Steam Cloud come back. The PC's
own games and saves are never touched. Both wait until the session in the profile has
ended. A profile that an application or launcher in the settings always uses can be
deleted only after you change that entry under **Applications** and restart Pyroshine.

If a reset says that it cannot tell which games to keep, Steam's list of libraries in that
profile is damaged. Nothing was deleted. Tick the games as well to reset it anyway.

### Give a profile an icon

1. Select **Change** on the profile's card, or **Change icon** on the card of the Main profile.
2. Under **Icon**, choose one:

   | Choice | What the profile shows |
   | --- | --- |
   | **Letter** | The first letter of its name, on its color |
   | One of the built-in icons, such as **Rocket** or **Cat** | That icon, on its color |
   | **Your own picture** | A picture from the device that you use the page on |

3. The large icon at the top shows how it will look. Select **Save**.

For a picture of your own:

- It can be a PNG, JPEG or WebP file with up to 8 MB, 40 megapixels and 8192 pixels on each side. Of an animation,
  the first picture is used.
- The whole picture is fitted into a square, so a square one fills the icon. Pyroshine stores only that small copy.
- **Remove picture**, or choosing another icon, deletes that copy once no other profile has it.

An icon stays when you reset the profile, and goes when you delete it. A copy of the profile has it too.
A [backup](#back-up-and-restore-the-settings) says which built-in icon a profile has, but does not hold your own
pictures: a restored profile shows its letter if this PC does not have the picture any more. Choose it again then.

### Copy a profile

1. End the session in the profile, if there is one.
2. Select **Copy** on its card and choose a name.
3. Read how much space the copy takes. On btrfs and XFS it is usually none at first: both profiles use the
   same files on the disk until one of them changes them. On ext4 every file is stored again. A copy
   leaves at least 1 GiB free: if the disk runs short, it stops, and nothing is left of it.
4. Select **Copy**. The card shows how far it is, and the new profile appears when it is complete.
5. Select **Choose devices** on its card. It has none yet.

The copy is signed in with the same Steam account, and Steam may ask to sign in again. For another person,
tick **Copy without the Steam sign-in, settings and saves**: the copy then has what a
[reset](#change-copy-reset-or-delete-a-profile) keeps, such as the games that the profile installed.

The games come with everything in their folders. A program that the first person's games or Steam put there
can run when the next person starts such a game, and Steam's file for each game names the
account that installed it. So use this for people who trust each other; for somebody you do not know, create a new
profile instead.

A copy of a [profile for visitors](#a-profile-for-visitors) empties itself, too. While such a profile still has the
files of its last visitor, it is not copied; try again once it was emptied.

You can go on using the PC meanwhile. While something streams, the copy waits. Starting the profile
that is copied stops the copy, and so does **Stop copying**; nothing is left of it then. Until it is
done, that profile cannot be reset or deleted.

| Problem | What to do |
| --- | --- |
| **This PC cannot share its games with profiles** | The message says why. Once that is solved, open the page again. Until then, set the profile's shared games to **None** and install games in its own Steam |
| A profile does not start because its shared games cannot be prepared | The message says why. To start it without them, set its shared games to **None** |
| A device lists no Steam games | Its profile does not use the PC's games and has none of its own yet. Start **Steam** from the device and install some, or change its **Shared games** |
| **… is offered nothing** | The device has no profile, not even the Main profile. This comes from settings of an earlier version, or damaged ones. Select **Give it the Main profile**, or choose the device on the card of another one |
| A device does not see Desktop Mode or the PC's applications | It does not have the Main profile. Select **Choose devices** on the card of the Main profile. For Desktop Mode, also check its switch |
| A profile you did not create is listed | It was a Steam profile in an earlier version, or an entry in the settings names it. It works as before |
| Two profiles have the same name | A restored backup can cause this. The page then adds each profile's own ID; give one another name with **Change** |

Which folders are shared, and extra folders that profiles see, are under **Settings →
Profiles** ([configuration](CONFIGURATION.md#profiles)). To run one application always
in a profile, see [use another Steam account in the
stream](TIPS.md#use-another-steam-account-in-the-stream).

## Play in the browser

**Play** streams an application to the browser you are using, without
installing a client: video, audio, keyboard, mouse, touch, gamepads, an
on-screen controller and the microphone.

**Browser requirements.** A recent Chrome, Edge or Firefox with WebTransport
and WebCodecs. Use Firefox 155 or later: older versions, such as Firefox 153
ESR, lose packets when a large frame arrives, and the stream can then stop at
0 fps. Safari on iOS 26.4 or later has them too, but is not tested.
The page must be open as `localhost`/`127.0.0.1` on the host itself, or over
HTTPS. The codec is one that both the browser decodes and this GPU encodes:
HEVC or H.264. AV1 is not offered yet, because Chromium refuses its key frames.

**Play from another device.** The stream needs UDP to the host, on the page's
port. `ssh -L` forwards only TCP: through an SSH tunnel you can sign in and
manage Pyroshine, but **Play** cannot connect. Open the page
[directly over HTTPS](#access-from-another-device) instead, at the host's LAN
or VPN address, and allow UDP 47990 as well as TCP 47990.

**PyroWave in the browser.** Where the browser has WebGPU and this computer
encodes PyroWave, **Stream settings** also offers **PyroWave**: the least
delay, for several times the bitrate of HEVC (about 125 Mb/s at 1080p60), so
use it on a fast wired network. Automatic never chooses it. Choosing it raises
a lower bitrate to what the picture needs, and **Full chroma (4:4:4)** keeps
colour at full resolution for about half more bitrate. HDR works with PyroWave
too. Chrome and Edge on Linux need `chrome://flags/#enable-unsafe-webgpu` and
`chrome://flags/#enable-vulkan` turned on for WebGPU. Nightjar remains the
client for PyroWave's own transport, its pacing and link-speed budget.

1. Open **Play**. The application that is running comes first, then the ones
   this browser played most recently, then the rest by name.
2. Choose an application with the mouse, the arrow keys or a gamepad's D-pad.
3. Optional: open **Stream settings** (Y or Start on a gamepad) to set the
   resolution, frame rate, bitrate, codec, HDR and audio layout. This
   browser remembers them. **This screen** streams at the size the stream
   is shown at: the display's pixels in full screen, the window's pixels
   otherwise. **Full screen** decides which one a stream starts in, for
   every application.
4. Press **Play** (Enter, or A on a gamepad; double-clicking a poster also
   plays it).

**Settings for one application.** Right-click a poster, long-press it on a
touch screen, or press the context menu key to open its settings. They start
as the defaults; the first change gives that application its own settings,
and its poster shows a settings badge. The switch at the top of **Stream
settings** moves between **All games** (the defaults) and the selected
application. **Use the defaults again** removes an application's own
settings. Resuming a session uses its application's settings.

A stream started from a gamepad does not open in full screen, because
browsers allow that only after a click or key press. Use the stream bar's
**Full screen**.

**Stream bar.** Move the pointer to the top edge (or tap it) for **Full
screen**, the on-screen controller, **Microphone**, **Statistics**,
**Disconnect** (the session keeps running) and **Stop session**.
With **This screen**, switching full screen on or off changes the stream to
the new size, so the whole picture stays visible at its full sharpness: the
stream reconnects at the new size, which takes a moment, and the game's
display on the host changes size with it.

| Shortcut | Action |
| --- | --- |
| Ctrl+Alt+Shift+Q | Disconnect |
| Ctrl+Alt+Shift+Z | Release the mouse |
| Ctrl+Alt+Shift+X | Toggle full screen |

**On a phone or tablet.** The **⋯** button at the top of the stream opens a menu
with everything in the stream bar, and:

| Control | What it does |
| --- | --- |
| **Keyboard** | Opens the device's keyboard, with a row of the keys it lacks (Esc, Tab, Ctrl, Alt, arrows, F1 to F12; swipe for more). Ctrl, Alt, Shift and Win stay down for the next key. **Done** closes it. |
| **Touch: trackpad** / **Touch: direct** | Moves the mouse like a touchpad (tap to click, two fingers to right-click or scroll), or sends touches where they are on the picture. |
| **Controller** | Shows a gamepad on the screen, with sliders for its size and how visible it is. |
| **Stop session** | Ends the game after a second tap. |

The system's Back opens this menu, and Back again leaves the stream while the
session keeps running. After you lock the device or use another app, the stream
connects again when you return, as long as the session still runs. With **This
screen**, the stream is always in landscape: turn the device for the full
picture. Typing assumes that the PC uses a US keyboard layout; characters
outside it, such as accents, reach only applications that accept Ctrl+Shift+U
codes.

**Sessions.** The browser is a client like Moonlight. A Nightjar or Moonlight
client that resumes the session takes it over, and **Resume here** continues
a session whose client left. A session that another device is streaming is not
taken over: end that stream first. Nor is one that a device started in a profile with a
[PIN](#protect-a-profile-with-a-pin): continue it on a device of that profile, or end it.

**Network.** The stream uses the page's port over UDP (47990 by default) with
WebTransport, encrypted with a certificate the page pins. The page's address
rules apply to it too.
`[management] browser_streaming = false` turns browser streaming off.

## Applications

**Applications** lists everything clients can be offered, with the box art
clients show: your own (manual) entries and the games Pyroshine found through
its scanners (Steam, Lutris, Heroic, Epic Games Launcher, Bottles, Faugus
Launcher and desktop entries). Installed, removed and renamed games appear here and in clients'
lists within seconds, without a restart. An active stream is never
interrupted, even when its game is removed or hidden.

- **Search** matches titles, launchers, launcher IDs (such as a Steam app ID)
  and the ID clients use. Filters show one source, or only offered, hidden or
  not offered entries. Large libraries show a page at a time.
- The **switch** next to a discovered game shows or hides it from clients.
  The choice survives restarts, rescans and upgrades, and a hidden game keeps
  its ID, so clients treat it as the same game when it returns.
- **Add application** adds your own entry: a title and the command to run,
  plus optional box art, scale, hooks and timeouts. **Edit** on a **Manual**
  entry changes or removes it. A discovered game with the same title as a
  manual entry is marked *replaced*; clients get the manual entry.
- **Duplicate** marks a desktop shortcut to a game another scanner already
  offers, or the same game found twice.
- **Rescan** reads every launcher again, for example after changing files the
  watchers cannot see.

The **Overrides** badge marks saved per-game settings for discovered games.
Manual applications also show it when a controller, touchpad or frame limit
setting explicitly overrides a global value, even if the two values match.
The badge updates as soon as the settings are saved. The **Hidden** badge
updates when the visibility toggle succeeds.
Return these settings to **Global setting** or clear the optional numbers to
restore inheritance.

Choose **Edit** beside a discovered application to customize its settings
without changing its identity or visibility. Scalar controls distinguish
**Inherit**, **Set** and (for optional fields) **Clear inherited value**.
Hook lists have **Inherit**, **Append** and **Replace** policies, and environment
values can be set or removed from the inherited application configuration.
**Reset overrides** removes only the per-application settings, not the game.
Overrides for currently absent games remain editable below the library.
As with manual applications and scanner settings, saved changes require a
restart; hiding/showing remains immediate. See
[application overrides](CONFIGURATION.md#application_override).

Under **Game launchers**, each scanner has a card: how many games it
provides, when it last scanned and how long that took, and whether changes are
seen at once (**Watching**) or by the periodic check. If a library cannot be
read, for example a Steam library on a drive that is not mounted, the card
says why and what to do. Its games stay offered from the last good scan
(marked *Offline library*) until the drive is back.

- **Add launcher** adds a Steam, Lutris, Heroic, Epic Games Launcher, Bottles,
  Faugus Launcher or desktop-entry scanner with its usual paths and command filled in. **Edit**
  on a card changes its library location, command and options, or removes it.
- **Discovery options** turns automatic updates on or off and sets the
  periodic check (see [`[library]`](CONFIGURATION.md#library)).

Application and launcher changes are saved to the configuration file with the
same checks as **Settings**, and apply after a restart (**Restart now**).

## Settings

**Settings** opens on its **Configuration** tab, which edits the server's
options. Its sections are tabs at the side of the page; on a phone they are a
list that opens each one. This guide names them as **Settings → *section***:

| Group | Section | What you find there |
| --- | --- | --- |
| Streaming | **Video** | HDR, GPU, encoder and capture |
| | **Audio & microphone** | Audio quality and the client's microphone |
| | **Controllers & keyboard** | Controller type, motion, the Home shortcut and the keyboard layout |
| | **Connection quality** | Error correction, packet size, pacing and the client timeout |
| Games & desktop | **Game Mode** | Steam mode, frame limit and sandbox devices |
| | **Desktop Mode** | Streaming your signed-in desktop |
| Access | **Pairing & encryption** | New pairings, LAN and WAN encryption, the server's certificate |
| | **Network & ports** | The address and ports clients connect to |
| | **Web interface** | Address, HTTPS and browser streaming of this interface |
| Server | **General** | Host name, sleep and the tray icon |
| | **History & logs** | Session history, extra logging and this browser's preferences |

- **Search settings** finds a setting in any section by its name, description
  or `config.toml` key, advanced ones included.
- **Show advanced** reveals less common settings. Your browser remembers the
  choice.
- Settings that have no effect with your current choices are hidden, such as
  the custom frame rate while the frame limit is off. Search still finds them
  and says when they apply.
- A setting that differs from its default shows the default and a **Reset**
  button. Like any other change, a reset applies after you save and restart.

Applications and game launchers are on the [Applications](#applications) page
instead. Every setting is described in the
[configuration reference](CONFIGURATION.md).

Saving checks the whole file and keeps your other settings and comments.
Invalid values are refused with the field highlighted. If the file changed
since the page loaded it (another browser, a text editor), saving reports a
conflict and overwrites nothing.

Changes you have not saved stay on the page when it loses its connection to the PC
for a while. If the file changed in the meantime, the page says so when it is back.

Saved settings apply when Pyroshine restarts, which ends active streams:

1. Select **Restart now** in the notice after saving, or **Restart Pyroshine**
   on **Logs → Diagnostics** or **Settings → Maintenance**.
2. Confirm. The page shows that Pyroshine is restarting and reconnects when it
   is back. Pyroshine restarts itself; it does not need systemd for this.

From a terminal, run `sudo systemctl restart "pyroshine@$USER"` instead.

NixOS generates a read-only configuration: change `services.moonshine.settings`
and rebuild instead ([NixOS](NIXOS.md#settings-and-upgrades)).

### Download NVIDIA TrueHDR

[Auto HDR](CONFIGURATION.md#auto-hdr-for-a-game-mode-application) expands SDR games to HDR
with Pyroshine's own conversion. On a PC with an NVIDIA RTX graphics card it can use NVIDIA's
TrueHDR instead. The files for that are NVIDIA's proprietary software, so Pyroshine does not
contain them. You can have it download them from NVIDIA:

1. Open **Settings → Video** and find **NVIDIA TrueHDR runtime** below the picture settings.
   If it says **Not available on this PC**, the reason is next to it: for example, the graphics
   card that Pyroshine streams with is not from NVIDIA.
2. Select **Download**. Read NVIDIA's license terms, which are linked there, and tick the box if you accept them.
3. Select **Download** again. The PC downloads 444 MB from `pypi.nvidia.com`, checks the file and
   unpacks it. That takes about 330 MB on the disk, and about 1 GB for a moment. You can close the
   page; **Cancel** stops the download.
4. When the card says **Installed**, connect again. An HDR stream of an SDR game now uses TrueHDR:
   **Home** shows **Active · NVIDIA TrueHDR** under the **Video** details.

Leave **Auto HDR backend** on **Automatic** for this (an advanced setting). Automatic falls back to
Pyroshine's own conversion when TrueHDR cannot be used.

If the download fails, the card says why. Select **Try again** to start over.

To delete the files, select **Remove**. If a stream has used TrueHDR since Pyroshine started, restart
Pyroshine first.

If `MOONSHINE_TRUEHDR_LIBRARY` is set for the service, Pyroshine uses
[that library](NATIVE_PRESENTATION.md#a-runtime-of-your-own) and offers no download.

### Desktop Mode controls

**Settings → Desktop Mode** shows, below its settings, why
native Desktop Mode is unavailable (if it is), the active virtual mode,
remote audio routing and a reconnect countdown.

- **Authorize remote input** opens a consent dialog on the host without
  changing displays.
- **Restore desktop** restores the displays and audio and ends Desktop Mode.

**Devices that see Desktop Mode** has a switch for each device. See
[choose who sees Desktop Mode](#choose-who-sees-desktop-mode).

**Home** links here while Desktop Mode waits for a reconnect or could not
restore the displays. See [Desktop Mode](DESKTOP_MODE.md) for setup and for
recovery when the server is not running.

## Stream status

**Home** shows the active application and client, the duration, video and
audio formats, the encoder and GPU, and streaming performance. The application
name follows the game in the foreground; **Moonlight application** keeps the
entry the client started. A disconnected session keeps its status until it is
stopped. Frame pacing tells VRR from fixed refresh.

While streaming:

- **Diagnosis** says what limits the stream on the host, with what to change:
  for example an encoder that cannot keep up, a game rendering below the
  stream's frame rate, packets the network could not carry, video the client
  lost (how much of a block a burst took against the parity, and whether the
  host's own network queue dropped packets), or frames that need composition.
  Apart from the client's loss reports, the host cannot see problems on the
  client or beyond its own network socket.
- **Live graphs** plot the last two minutes, one point per second: frame
  latency stacked by pipeline stage with the slowest frame as a line, the
  bitrate on the wire with keyframes marked, the frames sent and the game's own
  frame rate against the target, the FEC parity the frames carried with the
  largest share of a block the client lost and the seconds in which it reported
  repaired or lost blocks, the network (round-trip time to the client, time
  waiting for the video socket, host queue drops and the client's requests to
  recover from loss), and GPU and video encoder load. Point at a
  graph (or touch it) to read a moment; the latency graph lists every stage.
  Turn off **Follow** to hold the picture while data keeps arriving. After the
  stream ends, Home keeps its graphs, dimmed, until the next session starts.
- **Capture path** shows whether frames go straight from the game to the
  encoder (**Direct export**) or are composited first, and why.
- **GPU** shows how busy the capture GPU and its video encoder are, clocks,
  temperature, power and video memory, and how much GPU time the game and
  Pyroshine each used. Values a driver does not report are left out. NVIDIA
  readings come from NVML, which samples a process only while it is busy, so
  light work can show **No recent sample**.

When a session ends unexpectedly, **Home** names the cause, such as the game's
exit status or signal and how long after launch it ended.

To list only warnings in **Diagnosis**, turn off **Informational findings** in
**Settings → History & logs**. This preference applies to this
browser at once; **Copy diagnostics** still includes every finding.

## Diagnostics

**Logs → Diagnostics** lists:

- **Recent problems:** rejected launches, refused codec or HDR requests and
  unexpected stops, each with what to do.
- **Host checks:** the startup health check, with a fix for each failed check.
  **Run checks** repeats them without restarting. While a session streams, it
  keeps the startup GPU results instead of probing the GPU again.
- The version, GPU, verified codec profiles and ports.

**Copy diagnostics** copies one JSON report for a bug report. **Save support
bundle** downloads a `.tar.gz` with that report, the last two minutes of
stream statistics, host and GPU details, the configuration and the service
log. Both are redacted: the home directory, user and host names, the server
name, client names and IDs, certificate fingerprints and IP addresses become
placeholders. `pyroshine diag` writes the same bundle from a terminal
([details](TIPS.md#collect-a-support-bundle)).

## Session history

**Logs → Session history** lists past sessions, newest first: the application
(and the game started from it), the client, when and for how long, the
negotiated mode, codec and HDR, disconnects and resumes, and how the session
ended. Open a session to see:

- **What was negotiated:** mode, codec, encoder, packet size, encryption, the
  FEC policy, how PyroWave frames were paced and the wired link speeds, and
  the Pyroshine version that recorded it.
- **Events:** disconnects, resumes, a stream mode that changed on resume, and
  the stop.
- **A summary:** frame rate and the game's own frame rate, bitrates, FEC
  parity with how long it was on and at its maximum, packets the client
  reported missing with the blocks repaired and lost, the worst burst against
  the block size and parity, round-trip time, host queue drops and socket
  waits, the keyframes and reference invalidations the client requested,
  audio underruns, keyframes, dropped frames and packets, how many frames were
  composited, per-stage times, GPU load and temperature, and recurring
  findings, compared with the previous session of the same application.
- **The graphs Home shows, over the whole session:** one point per second for
  sessions up to about six minutes; longer sessions average neighbouring
  seconds, keeping the slowest frame and every loss report. Gaps are times
  without a client. Sessions recorded by earlier versions have no graphs.

Everything is measured on the host except the client's reports of lost
packets and requests to recover from loss. **Only unexpected stops** lists
failed sessions.

History is stored on the host in `~/.local/share/moonshine/history.sqlite3`,
for 90 days and at most 1000 sessions by default. A session's graphs take
at most about 300 KB however long it streamed. See
[`[history]`](CONFIGURATION.md#history) to change this, stop recording client
addresses, or turn history off. **Clear** deletes it. If history cannot be
written (full or read-only disk), the page says so; streaming is never
affected.

## Updates

**Settings → Updates** checks the project's GitHub releases: once a day when
you turn on automatic checks (off by default), or when you select **Check
now**. Choose stable releases only, or include prereleases. When a newer
release exists, **Settings** and the bell show it on every page, and the
**Updates** tab links to its release notes and shows the update steps for how
this host was installed, or general ones if Pyroshine cannot tell. Pyroshine
never downloads or installs an update itself. Dismiss a release to stop reminders
about it.

## Maintenance

**Settings → Maintenance** shows the running version, configuration file and
process, **Restart Pyroshine**, the commands to restart the service and read
its log, the administrator password and the signed-in browsers.

### Back up and restore the settings

A backup is one file with everything you set: the configuration with its applications
and scanners, the games you hid, and each device's name, permissions and stream
settings.

1. Select **Settings → Maintenance → Save a backup**. The browser downloads
   `pyroshine-settings-<date>.json`.
2. To go back, or to set up another PC, select **Restore from a file** and choose it.
3. Check what changes, then select **Restore**. The page warns if a profile that is in use would
   [empty itself](#a-profile-for-visitors) again, which deletes its sign-in, saves and games after its next use, and if a
   device would get other profiles, or get or lose Desktop Mode.
4. Select **Restart Pyroshine** if the page asks for it.

A backup has no passwords, keys or certificates, so it pairs no devices: pair them with
the other PC first, and then restore. It does hold the commands you configured, so
restore only files that you made. Device settings that the file does not have go back to their
defaults: a backup from an older version, for example, resets each device's family, display luminance
and Auto HDR values. Each PC keeps its own certificate files and web interface folder. A profile is in the backup with its name and settings only: its files, with
the sign-in, saves and games, stay on this PC, and so does a [picture of your own](#give-a-profile-an-icon).

The settings from before a restore stay on this PC, in
`~/.local/share/moonshine/backups/` (the newest five). Restore such a file the same way
to undo.

## Desktop tray

While you are signed in to a desktop, the service shows a tray icon with
pairing notifications. It starts the tray when your desktop session appears
(also when you sign in after the service started) and stops it when you sign
out. On a headless host, or with `[management] tray = false`, it never starts.

The tray is a separate process and holds no streaming resources: hiding it, or
a crash, leaves the server, the web interface and any stream running. After a
crash the service starts it again. Every management task opens in the
browser, where you sign in as usual; the tray never passes a password or
token to the page. Its management connection uses the daemon’s private bus;
the icon, notifications and launcher activation remain on the desktop bus.

| Tray icon | Meaning |
| --- | --- |
| Logo | Ready |
| Green play | Streaming |
| Amber pause | Disconnected; the application can be resumed |
| Blue dots | Starting or reconnecting |
| Grey square | Ending the session |
| Red exclamation | Cleanup failed; the service is restarting |
| Indigo keypad | A pairing request is waiting |
| Grey logo | Service unavailable |

Left-click opens **Home**, or the waiting pairing request. The menu shows the
session (application, mode, codec, HDR, client) and opens **Pyroshine**,
**Pair a Client** (or the waiting request), **Session History** and
**Updates**. **End Session** closes the streamed application and disconnects
the client, without a browser; save your progress first. **Hide Tray Icon**
closes only the tray. It comes back when you select **Pyroshine** in the
application menu (or run `pyroshine open`), at your next desktop sign-in, or
when the service restarts.

Pairing requests share one notification, which a retrying client replaces
rather than repeats; clicking it opens that request. Failed launches and
unexpected stops notify at most once a minute. Without the tray, the web
interface shows the same requests and problems, and the server shows a basic
notification of its own.

KDE Plasma shows the icon natively. GNOME needs the "AppIndicator and
KStatusNotifierItem Support" extension; other panels need a
StatusNotifierItem host. Without one, use the application-menu entry
(`pyroshine open` from a terminal). To turn the tray off, switch off
**Settings → General → Desktop tray icon**
(`[management] tray = false`) and restart.

## Troubleshooting

| Symptom | Action |
| --- | --- |
| The page does not load | Check `systemctl status "pyroshine@$USER"` and that the log shows **Web management interface available**. Over SSH, keep the tunnel open. |
| **Pyroshine can't be reached** on the page | The service stopped or is restarting; the page reconnects by itself. |
| **Open Pyroshine through its own address** | Use `127.0.0.1` (or `localhost`), or add the name to `allowed_hosts`. |
| The page says it is from another version | Reload it after an upgrade. |
| No pairing request appears | Check the server and network. If **Settings → Pairing & encryption → Allow new pairings** is off, turn it on, save and restart. [More pairing help](TIPS.md#pairing-does-not-complete). |
| No pairing notification | Open **Clients**, retry pairing, and check the desktop's notification settings. |
| A launch or stream fails | Read **Logs → Diagnostics → Recent problems**; see [failure causes](TIPS.md#read-why-a-launch-or-stream-failed). |
| No tray icon | Check the desktop support above and that the service runs as your user. `journalctl -u "pyroshine@$USER" -g tray` shows when it found your desktop session. |
| The browser does not open | Install `xdg-desktop-portal` or `xdg-utils`, or open the address yourself. |

Use `sudo journalctl` if you are not allowed to read the journal.
