# Pyroshine changelog

Notable changes in the Pyroshine fork, newest first. Release dates use YYYY-MM-DD.
Earlier Moonshine releases and their original contributor attribution are kept
in the [upstream changelog](UPSTREAM_CHANGELOG.md).

Fork entries below were reconstructed from local tags and their commits. Early
tags did not always match the embedded Cargo version or follow commit order;
those discrepancies are recorded rather than rewriting release history.

Add upcoming changes under **Unreleased**. The release workflow requires a dated,
nonempty entry matching both the tag and workspace version and publishes that
entry as the GitHub release notes. See [releasing](RELEASING.md).

## [Unreleased]

## [v0.27.0] - 2026-12-31

### Added

- **Auto HDR: SDR games in HDR** (Game Mode, devices that stream in HDR). Pyroshine can expand the picture of an SDR game to HDR while it streams with 10-bit HEVC, 10-bit AV1 or PyroWave, in 4:2:0 or 4:4:4. It recognizes Steam games, and Lutris games that run with Wine's Wayland driver if Lutris starts a program named like the game. Games with their own HDR stay as they are, and the cursor and Steam's notifications keep their normal brightness. Brightness and strength can be set for the PC, for one application and for one device. It is on by default: see **SDR games now stream in HDR** below. Not yet tested on a graphics card that encodes AV1. See [Auto HDR for an application](CONFIGURATION.md#auto-hdr-for-a-game-mode-application) and [which pictures are expanded](NATIVE_PRESENTATION.md#auto-hdr-eligibility).
- **Auto HDR with NVIDIA TrueHDR** (optional, NVIDIA RTX graphics cards). Under **Settings → Video** you can have Pyroshine download NVIDIA's TrueHDR runtime, and Auto HDR then uses it. The files (444 MB) come from NVIDIA's own server and are NVIDIA's proprietary software: Pyroshine does not contain them, and downloads them only after you accept NVIDIA's license terms. You can remove them there too, or use a runtime that you installed yourself. Without the runtime, or if it cannot start, Auto HDR uses Pyroshine's own conversion. See [download NVIDIA TrueHDR](MANAGEMENT.md#download-nvidia-truehdr).
- **See whether Auto HDR is at work.** In an HDR stream, the **Video** details on **Home** show whether the picture is being expanded, and with which conversion. See [stream details](MANAGEMENT.md#stream-details).
- **Tell Pyroshine which client a device uses** (Game Mode). Choose the device's type and its client, the **Family**, when you pair it or later under **Clients**. For Moonlight macOS Enhanced, Moonlight V+ for PC and VoidLink, Pyroshine then acts like Foundation Sunshine, a host that these clients have extras for. In the same settings you can enter how bright the device's HDR display is, for clients that do not tell it, and tune or block Auto HDR for this device. See [manage clients](MANAGEMENT.md#manage-clients) and [HDR display luminance](CLIENT_INTEGRATION.md#hdr-display-luminance).
- **Cursor in video** (Game Mode). If a device shows no mouse pointer, turn this on in its settings: the pointer is then part of the picture, and Nightjar's Automatic mouse mode is not available. See [manage clients](MANAGEMENT.md#manage-clients).
- **Dolby Vision** (Game Mode, NVIDIA graphics cards, off by default). Games with their own HDR can stream in Dolby Vision 8.1 or 8.4 to clients that ask for it and show the video directly, such as Moonlight macOS Enhanced. It needs 10-bit HEVC in 4:2:0 and limited color range, and NVENC as the encoder. A device that cannot get it receives ordinary HDR, or HDR10+ if it asked for that too. See [set up Dolby Vision](NATIVE_PRESENTATION.md#dolby-vision-81).
- **HDR10+** (Game Mode). Clients that ask for it get the brightness of every picture along with HDR10, for games with their own HDR and for Auto HDR with Pyroshine's own conversion. It needs 10-bit HEVC with NVENC as the encoder, or 10-bit AV1 in 4:2:0 with any encoder. If a client asks for a kind of HDR that it cannot get, Pyroshine tells it why. See [HDR10+](NATIVE_PRESENTATION.md#hdr10-metadata) and [what a client can ask for](CLIENT_INTEGRATION.md#dynamic-hdr-offers-in-game-mode).
- **HDR in HLG** (Game Mode), for devices whose screen or client uses HLG instead of HDR10. It works with 10-bit HEVC and AV1, in 4:2:0 and 4:4:4, and with PyroWave, where the graphics card passes Pyroshine's check at the start. Nightjar chooses it for a screen that has HLG but not HDR10. Auto HDR expands a game in HLG only if you set the game to **Explicit SDR**. See [HLG output](NATIVE_PRESENTATION.md#hlg-output).
- **Full color detail for devices that decode only 4:2:0** (Game Mode, Nightjar, NVIDIA graphics cards). Nightjar can get a 4:4:4 picture packed into an ordinary HEVC or AV1 stream, in SDR and in HDR10. With HEVC it can also have HDR10+. See [packed full chroma](CLIENT_INTEGRATION.md#packed-full-chroma-in-game-mode).
- **10-bit HEVC in 4:4:4 with NVENC**, in SDR and HDR. Until now only Vulkan and VA-API encoded it. It needs an NVIDIA graphics card that passes Pyroshine's check at the start. See [GPU compatibility](GPU_COMPATIBILITY.md#how-profiles-are-probed).
- **PyroWave for Moonlight V+ for PC** (Game Mode, experimental). Builds of Moonlight V+ with the AlkaidLab decoder can stream with PyroWave in SDR, HDR10 and HLG, in 4:2:0 and full color range. A client that can show 4:4:4 or limited range may ask for those too. See [setup and compatibility](PYROWAVE_COMPATIBILITY.md#foundation-pyrf-for-moonlight-qt-v).
- **Dolby and uncompressed sound for more clients** (Game Mode, stereo and 5.1). Nightjar can choose AC-3 or E-AC-3 when the device's audio output plays them. Clients such as Moonlight macOS Enhanced can choose AC-3, E-AC-3 or uncompressed PCM, and can go back to Opus when this PC cannot encode what they ask for. AC-3 and E-AC-3 need FFmpeg's libraries on this PC, in the version that Pyroshine was built with. See [Dolby sound in Nightjar](CLIENT_INTEGRATION.md#rubylight-dolby-audio) and [in other clients](CLIENT_INTEGRATION.md#foundation-audio-in-game-mode).
- **More of Moonlight V+ for PC works** (Game Mode). Choose it as the device's **Family**. In SDR streams the device then draws the mouse pointer itself, so that it follows your hand without the stream's delay; in HDR streams the pointer stays in the picture. Pyroshine also captures each picture when the game shows it, for screens with a variable refresh rate, unless you turned **VRR capture** off. See [the local pointer](CLIENT_INTEGRATION.md#moonlight-qt-v-local-cursor-in-game-mode) and [capture pacing](PIPELINE_OPTIMIZATION.md#capture-pacing-and-source-timing).
- **More of Moonlight macOS Enhanced works** (Game Mode, experimental). Choose it as the device's **Family**. You can then change the size, frame rate, bitrate and display scale while you stream, and its **Connect** button opens your Desktop Mode entry, or an application that you named "Desktop". See [which entry Connect opens](CLIENT_INTEGRATION.md#experimental-macos-live-controls).
- **Bitrate that follows the network in Moonlight V+ for PC and Moonlight macOS Enhanced** (Game Mode; H.264, HEVC and AV1). They can tell Pyroshine how the network does, and it lowers and raises the bitrate. Moonlight macOS Enhanced can also measure the download speed while nothing is running. See [bitrate and speed test](CLIENT_INTEGRATION.md#foundation-abr-and-bandwidth-probe).
- **More to find HDR and connection problems with** (Game Mode, off by default). The log can show what a client asked for and what it got, and how bright the pictures of an HDR10 stream are. See [client diagnostics](CLIENT_INTEGRATION.md#game-mode-client-diagnostics) and [HDR luminance diagnostics](NATIVE_PRESENTATION.md#hdr-luminance-diagnostics).
- **The web interface works like an app on a phone.** Added to the home screen, it has Pyroshine's icon and opens without the browser's bars (on Android, only with a certificate the phone trusts). The pages have a navigation bar at the bottom and keep clear of the notch. See [add it to a phone's home screen](MANAGEMENT.md#add-it-to-a-phones-home-screen).
- **Touch controls for playing in the browser.** A **⋯** button opens a menu with large buttons. You can type with the phone's own keyboard, with Esc, Ctrl, arrows and function keys above it, and set the size and visibility of the on-screen controller, which now also shows on bright pictures. Back opens the menu instead of leaving the page. After you lock the phone or switch apps, the stream connects again. See [play in the browser](MANAGEMENT.md#play-in-the-browser).
- **Permissions for each paired device.** Under **Clients → Permissions** you can now decide whether a device may start applications, use other devices' sessions, and send keyboard, pointer, controller or microphone input. A change applies at once, even while the device streams. Devices keep full access until you restrict them. The permission model is based on upstream Moonshine's, by Hans Gaiser. See [client permissions](SECURITY_ADMINISTRATION.md#client-permissions).
- **Nightjar's statistics overlay shows what the host does.** The overlay's **Statistics** and **Debug** views now also show how long each picture spends on the PC and in its encoder, the time from capture to your screen, how many frames per second the game presents and Pyroshine captures, encodes and sends, and the PC's CPU and GPU load, clocks, temperature, power and video memory. It works with every codec, in Game Mode and Desktop Mode, and needs no setting on the host. Nothing is sent to a client that does not ask. On Android, Nightjar asks only Rubylight hosts for the time on the PC, so that line stays empty there. The frame rates and hardware readings are based on upstream Moonshine's, by Hans Gaiser. See [client integration](CLIENT_INTEGRATION.md#statistics-overlay).
- **Nightjar draws the mouse pointer itself, and switches mouse modes on its own** (Game Mode; based on upstream Moonshine's, by Hans Gaiser). In menus, launchers and strategy games the pointer now moves on your own screen without waiting for the stream, with the game's own pointer image. When a game hides the pointer for mouse look, Nightjar captures the mouse, and gives it back when the pointer returns. This is Nightjar's **Automatic** mouse mode, its default, so the mouse behaves differently from the first stream after this update; choose **Captured** in Nightjar for the previous behavior. Desktop Mode is unchanged. See [client integration](CLIENT_INTEGRATION.md#pointer-drawn-by-the-client).
- **Nightjar's Games page shows this PC's games.** Pyroshine now serves the part of Rubylight's native API that Nightjar's Games page and stream menu need: games with their store, a running game with **Resume** and **Quit game**, **End session**, and pausing on Android. Favorites, hidden games and settings for single games stay as they are. See [client integration](CLIENT_INTEGRATION.md#native-api).
- **Play times and collections in Nightjar.** Steam and Lutris games show when and how long you played them on this PC, and Steam games the collections they are in, except hidden games. See [play times](APPLICATION_CATALOG.md#play-times-and-collections).
- **Turn the PC off from a device.** Nightjar can put the PC to sleep, hibernate it, restart it or shut it down while nothing is running. It is off until you set it up once and allow it for the device: see [turn the PC off from a device](TIPS.md#turn-the-pc-off-from-a-device).
- **Continue a game on another device.** When a game already streams to another device, Nightjar says which one and offers **Continue here**. The other device then shows where the game went. Name your devices under **Clients** in the web interface.
- **Keep the stream when your device changes networks** (Nightjar; based on upstream Moonshine's, by Hans Gaiser). When a laptop goes from its cable to Wi-Fi, or a phone to another network, the stream moves along in about a second instead of ending. The device must still reach this PC at the same address. See [change networks during a stream](TIPS.md#change-networks-during-a-stream).
- **Back up and restore your settings.** **Settings → Maintenance** saves the settings, applications, hidden games and each device's settings in one file, and restores it here or on another PC after showing what changes. See [back up and restore](MANAGEMENT.md#back-up-and-restore-the-settings).
- **Settings for each device.** Under **Clients → Settings** you can give one device a highest bitrate, automatic bitrate, a frame limit, night mode or headphone surround of its own. Everything else follows the PC's settings. See [manage clients](MANAGEMENT.md#manage-clients).
- **Hear the game on the PC too** (Game Mode; based on upstream Moonshine's, by Hans Gaiser). **Keep PC audio playing** in Nightjar, and the matching option in Moonlight, now work: the game's sound also comes out of the PC's own speakers.
- **Night mode and headphone surround** (off by default; based on upstream Moonshine's, by Hans Gaiser). Night mode brings quiet sounds up and loud ones down. Headphone surround places a game's 7.1 sound around you on ordinary headphones. Switch them on the **Audio** page of Nightjar's in-stream menu, or for every stream under **Audio & microphone** in the settings.
- **Change the resolution and frame rate during a stream** (Game Mode; based on upstream Moonshine's, by Hans Gaiser). Nightjar's **Stream size** in its in-stream menu, and its automatic quality, now work with Pyroshine without a reconnect. For H.264, HEVC and AV1.
- **Automatic bitrate for slow or busy networks** (Nightjar, off by default; based on upstream Moonshine's, by Hans Gaiser). With `[stream.video].adaptive_bitrate`, or **Adapt the bitrate to the network** in the settings, Pyroshine lowers the bitrate when the connection cannot keep up and raises it again afterwards, and Nightjar's overlay says so. For all codecs, PyroWave included.
- **Error correction chosen in Nightjar** (based on upstream Moonshine's, by Hans Gaiser). Its **Error correction** setting now works with Pyroshine: Automatic follows the loss Nightjar measures, or pick a fixed share. For H.264, HEVC and AV1; PyroWave keeps the PC's setting.
- **Smoother recovery from short dropouts with Nightjar** (based on upstream Moonshine's, by Hans Gaiser). After losing more than about a tenth of a second, the stream continues from a frame that Nightjar confirmed, instead of sending a large key frame. For H.264, HEVC and AV1 with Vulkan Video.
- **Copy and paste between Nightjar and a game.** Text and images copied on the device can be pasted in Game Mode, and the other way round. It is off until you allow **Clipboard** for the device and turn on Clipboard sync in Nightjar. See [copy and paste](TIPS.md#copy-and-paste-between-a-device-and-a-game).
- **Run your own commands from Nightjar.** Name commands under **Settings → General → PC commands** and allow a device to run them, for example to lock the screen from the couch. No device may until you turn on **Run PC commands** for it. See [run commands on the PC from a device](TIPS.md#run-commands-on-the-pc-from-a-device).
- **Stream Doctor in Nightjar.** When a stream stutters, Nightjar's Stream Doctor can now tell whether capture, conversion, encoding or sending on this PC made frames late, and try a lower bitrate with an undo.
- **Pair by scanning a code.** **Clients → Show code** in the web interface shows a QR code and a link with which Nightjar pairs without a PIN. See [pair without a PIN](MANAGEMENT.md#pair-without-a-pin).
- **Approve new devices from a paired one.** With the new permission **Approve new devices**, off by default, Nightjar lets another device in with the PIN it shows. New devices also appear with the name they give themselves. See [approve from another device](MANAGEMENT.md#approve-from-another-device).
- **Pause a game from Nightjar** (Game Mode; based on upstream Moonshine's, by Hans Gaiser). **Suspend game** on the **Power** page of Nightjar's in-stream menu stops the game, and everything it started, at once: it uses no CPU or GPU time and keeps its place until **Resume game**. You can disconnect and come back later; the game runs again when you do. Online games lose their connection while paused, and may treat that as leaving. Needs the packaged service, or another way to run Pyroshine with a cgroup of its own. On Android it is in the stream menu, too. See [client integration](CLIENT_INTEGRATION.md#pausing-the-game).
- **Pause the game after a disconnect** (Game Mode, off by default). With `[stream].pause_after_disconnect_secs`, or **Pause the game after a disconnect** in the web interface's streaming settings, the game is paused that long after you disconnect and runs again when you reconnect, with every client. Leave it off for online games and if downloads should go on. See [configuration](CONFIGURATION.md#stream).
- **End the game some time after a disconnect** (Game Mode, off by default). With `[stream].close_after_disconnect_secs`, or **End the game after a disconnect** in the web interface's streaming settings, the game is closed and the session ended when no client comes back in time. See [configuration](CONFIGURATION.md#stream).
- **The game's cover while it starts** (Game Mode, Nightjar, off by default; based on upstream Moonshine's, by Hans Gaiser). With `[stream].launch_curtain`, or **Cover the screen while a game starts** in the web interface's streaming settings, Nightjar shows the game's cover until the game's window is in front, instead of a black screen or Steam. It says when Steam updates the game or seems to wait for you, and **Show PC screen** is always there. See [client integration](CLIENT_INTEGRATION.md#launch-curtain).
- **The keyboard layout of your client** (Game Mode, Nightjar on Windows and Linux; based on upstream Moonshine's, by Hans Gaiser). With `[compositor.keyboard].layout = "client"`, keys type what their labels on your client's keyboard show, also when it has another layout than the host. The default is still the host's layout. See [configuration](CONFIGURATION.md#compositorkeyboard).
- **Controllers are there when a game starts** (Game Mode, Nightjar; based on upstream Moonshine's, by Hans Gaiser). Pyroshine makes the virtual controllers before it starts the game, instead of when the stream runs, for games that look for controllers only once. See [client integration](CLIENT_INTEGRATION.md#controllers-at-the-launch).
- **Pick the controller type for a game in Nightjar.** Nightjar's emulated controller setting now also offers the exact models, and comes before the host's own setting.
- **The pen's barrel roll** (Game Mode; based on upstream Moonshine's, by Hans Gaiser). Programs get the rotation of a pen about its own axis, for clients and pens that report it, such as Nightjar.
- **Nightjar knows that the host runs Linux.** Its shortcut menu then shows names such as Super, and its built-in shortcuts for Linux.
- **Nightjar says why there is no sound or why a controller does nothing.** Its in-stream menu now shows when the sound connection of your device did not reach the PC, when the PC could not make a virtual controller, and when the device's permissions block its input, each with what to do. (From upstream Moonshine, by Hans Gaiser.)
- **Nightjar can wake the PC through each of its network adapters**, not only the one it last used, and its remote connection check says whether Tailscale reaches the PC directly or through a slower relay. Wake-on-LAN still has to be on in the PC. (Based on upstream Moonshine's, by Hans Gaiser.)
- **A Steam account for each device** (Game Mode; based on upstream Moonshine's, by Hans Gaiser). You can give a device a separate Steam with its own sign-in and saves, a [profile](MANAGEMENT.md#profiles), so that two people can each play with their own account. Devices without one keep using the PC's Steam. See [give a device its own Steam account](TIPS.md#give-a-device-its-own-steam-account).
- **Safer pairing with Nightjar** (based on upstream Moonshine's, by Hans Gaiser). Nightjar now pairs over an encrypted connection in a way that does not give the PIN away to somebody who records it, and that fails if somebody sits in between with a certificate of their own. You enter the PIN, or use a pairing link, as before; Moonlight pairs as it did. See [how the PIN is checked](SECURITY_ADMINISTRATION.md#how-the-pin-is-checked), also for what it does not protect against.
- **Show PC screen lasts** (Game Mode, Nightjar; based on upstream Moonshine's, by Hans Gaiser). When you lift the game's cover with **Show PC screen** and the stream reconnects while the game still starts, the cover no longer comes back. Pyroshine's native API also tells how far the start is. See [client integration](CLIENT_INTEGRATION.md#launch-curtain).
- **Extra buttons of 8BitDo controllers** (Nightjar on Windows, macOS and Linux). An 8BitDo Ultimate 2 Wireless, Pro 3, Pro 2 or Ultimate 2C Wireless in D-input mode now appears on the PC as that controller, so Steam can assign L4, R4 and the back buttons separately, with gyro and rumble where the controller has them. Until now they became a DualSense or an Xbox controller without these buttons. If a game that does not use Steam Input ignores the controller, choose another **Controller type** for it. See [8BitDo controllers](NATIVE_CONTROLLERS.md#use-an-8bitdo-controllers-extra-buttons).
- **See which Steam games have an update waiting.** Nightjar's Games page now says so, with the size or how far the download is, before you press Play. Heroic games show when and how long you played them. Based on upstream Moonshine's, by Hans Gaiser. See [updates](APPLICATION_CATALOG.md#updates).
- **Test the network to this PC from Nightjar** (based on upstream Moonshine's, by Hans Gaiser). **PyroWave pace calibration** in Nightjar's settings measures how fast whole frames reach your device, and PyroWave streams are then sent at that speed. On a wired network set up for jumbo frames, Nightjar's **Jumbo frames** setting works, too; it lets PyroWave keep its error correction at very high bitrates. See [client integration](CLIENT_INTEGRATION.md#network-test).
- **Lossless sound** (Nightjar; based on upstream Moonshine's, by Hans Gaiser). With **Audio passthrough** on in Nightjar, sound arrives exactly as the game made it instead of compressed, in every speaker layout. It takes about 2.4 Mbit/s for stereo and 10 Mbit/s for 7.1.
- **Fewer sound dropouts on a lossy network** (Nightjar; based on upstream Moonshine's, by Hans Gaiser). While the network loses packets, Pyroshine sends each piece of sound twice. The bitrate stays the same: the picture gives up the little that the sound needs. Nothing changes on a network without loss.
- **7.1.4 surround sound** (Nightjar and other clients that offer it; based on upstream Moonshine's, by Hans Gaiser). Games that play sound from above now can: choose **7.1.4 surround** in the client. Clients with other speakers get the same sound as before.
- **HDR games know how bright your screen is** (Game Mode, Nightjar; based on upstream Moonshine's, by Hans Gaiser). Until now every HDR game was told that the screen reaches 10,000 nits. Wayland games and players now get the brightness of the screen you play on, also when you move the stream to another one. Nightjar takes it from your device, or from its **HDR display calibration** if you ran that.
- **Encryption that suits devices without AES instructions** (Nightjar; based on upstream Moonshine's, by Hans Gaiser). Older phones and TV boxes decrypt the stream with less effort: Nightjar asks for ChaCha20 there by itself. All other devices keep AES.
- **Nobody can tamper with the sound or the microphone** (Nightjar; based on upstream Moonshine's, by Hans Gaiser). With encrypted sound, Nightjar and Pyroshine now notice and drop packets that somebody changed on the way, and microphone packets that somebody recorded and sends again. Nightjar 7.4 and later use it by themselves.
- **Profiles: a small PC of its own for each person** (Game Mode). A profile has its own home folder on this PC, so its own Steam sign-in, saves and settings, with a name, a color and an icon. You can create, rename, reset and delete profiles, and the session history says which one a session ran in. The Steam profiles you already use stay, with their sign-ins and games, and are on the new page too. A device with a profile now lists only what runs in that profile: to see the PC's Steam games there too, open the profile under **Profiles** and set its **Shared games** to the PC's installed games, and to keep the PC's other applications and Desktop Mode, assign the device to the **Main profile** as well. The new [`[profiles]`](CONFIGURATION.md#profiles) settings hold what profiles share. If you run an older Pyroshine for a while, it knows no profiles and offers every device everything of the PC, but the profiles and their settings are back when you return to this version. The permissions and stream settings of your devices are not back after stable 0.26.0 or older ran, so a device from which you took a permission has it again: save a backup first, see [go back to an older version](INSTALLATION.md#go-back-to-an-older-version). Without a profile, nothing changes. The prereleases of 0.27 called a profile a console: what you set up there stays, under the new name.
- **A Profiles page in the web interface.** It shows each profile with its devices and the space it uses, and creates, changes, resets and deletes them; before it deletes anything it says what goes and what stays. On each profile's card you choose the devices that have it. The PC's own account, with its Steam, is there as the **Main profile**. An application, a launcher or an override under **Applications** gets its profile from the same list. **Home** and **Session history** name the profile of a session. See [profiles](MANAGEMENT.md#profiles).
- **A device plays in the profiles that you assign to it** (Game Mode). It lists the games of all its profiles in Nightjar or Moonlight, each game once, and nothing else: a child's tablet with a profile of its own sees neither the PC's other applications nor Desktop Mode, and cannot join other sessions. The page says what a device gets or loses before you save. A device without a profile has the **Main profile**, which is everything as before. So does one that you revoke and pair again: **Revoke** now says which profiles it loses. See [choose the devices of a profile](MANAGEMENT.md#choose-the-devices-of-a-profile).
- **Choose the profile when a game starts** (Game Mode). If several profiles of a device have the game, the stream begins with a screen that shows them with their icons. Choose one with a controller, keyboard, mouse or finger, and the game starts there. The client needs no support for it. A device with one profile, or a game that only one of them has, starts at once. If the game cannot start there, the screen says so and you can choose another profile; the PC's log has the reason. Leaving the screen, or not choosing for 5 minutes, ends the stream. See [choose a profile when a game starts](MANAGEMENT.md#choose-a-profile-when-a-game-starts).
- **Choose which devices see Desktop Mode.** Every device with the Main profile has it, and you can take it from single devices, on the **Profiles** page or under **Settings → Desktop Mode**. See [choose who sees Desktop Mode](MANAGEMENT.md#choose-who-sees-desktop-mode).
- **A PIN for a profile** (Game Mode). Select **Set PIN** on a profile's card on the **Profiles** page and enter four digits. Whoever starts something in that profile then types the PIN in the stream first, on a number pad that works with a controller, keyboard, mouse or finger. Every digit is also a controller button, shown on its key (1 is **X**, 2 is **Y**, 3 and 4 are the bumpers, 5 and 6 the triggers, 7 and 8 the stick clicks, 9 is **View** and 0 is **Menu**; a PlayStation controller shows its own names), so a PIN takes four presses. After five wrong PINs in a row, each further try waits a minute. A game that already runs does not ask again, Desktop Mode does not ask, and a backup has no PINs. See [protect a profile with a PIN](MANAGEMENT.md#protect-a-profile-with-a-pin).
- **Icons for profiles.** Choose one of 24 built-in icons for a profile, or upload a picture of your own; the Main profile can have one, too. The web interface shows it, and so does the screen to choose a profile in the stream. Without one, a profile keeps the first letter of its name on its color. See [give a profile an icon](MANAGEMENT.md#give-a-profile-an-icon).
- **Profiles play the games that are already installed.** The PC's Steam games show as installed in each profile, without a second copy: a profile stores only what it changes, and never changes the PC's games. You choose all games, none or some for each profile. This works on every Linux file system. New profiles see only the system, their own files and the folders you allow. Each person needs the games in their own Steam account or through Steam Families. See [share this PC's games](MANAGEMENT.md#share-this-pcs-games-with-profiles).
- **A profile for visitors** (Game Mode). Tick **Empties itself after each use** for a profile, and Pyroshine deletes its Steam sign-in, settings, saves and own games when a session in it has ended. The PC's shared games are there for the next visitor. Pausing or disconnecting deletes nothing. See [a profile for visitors](MANAGEMENT.md#a-profile-for-visitors).
- **Copy a profile** (Game Mode). **Copy** on the Profiles page makes a new profile with the same settings, games, Steam sign-in and saves, or without the sign-in, settings and saves. It says first how much space that takes: usually none at first on btrfs and XFS, where both profiles use the same files until one changes them. A copy waits while something streams, and starting the profile that is copied stops it. See [copy a profile](MANAGEMENT.md#copy-a-profile).
- **See how long each profile was played.** Its card on the **Profiles** page shows the time played in the last 7 and 30 days and the most played games. Time without a device and while the game is paused does not count. It comes from the session history. See [change, copy, reset or delete a profile](MANAGEMENT.md#change-copy-reset-or-delete-a-profile).
- **Try a lower input delay in games with V-Sync** (experimental, off by default). With **Late frame start** under **Settings** (`late_frame_callbacks` in the [`[compositor]`](CONFIGURATION.md#compositor) table), a game that finishes its frames early starts each one later, so the picture you get shows newer input. A game whose frames suddenly take longer can lose a frame now and then; turn it off again if you see that.

### Changed

- **SDR games now stream in HDR to devices that stream in HDR10** (Game Mode). With HDR turned on in the client, a recognized SDR game, such as one from Steam, is now expanded to HDR, with highlights of up to 1000 nits. Until now it was shown as plain SDR. Games with their own HDR, SDR streams, Desktop Mode and playing in the browser do not change. To turn it off:
  - for the PC, set **Settings → Video → Picture → Auto HDR** to **Off**;
  - for one application, choose **Edit** under **Applications** and set **Auto HDR** to **Off**;
  - for one device, set **Clients → Settings → Auto HDR permission** to **Block SDR expansion**.

  The first two apply after a restart of Pyroshine, the last one the next time the device connects. See [Auto HDR for an application](CONFIGURATION.md#auto-hdr-for-a-game-mode-application).
- **Restart Pyroshine after this update before you stream with PyroWave.** The update brings a new PyroWave library (1.1.1 instead of 1.1.0), which a Pyroshine that still runs from before the update refuses. Until you [restart the service](INSTALLATION.md#upgrades-and-configuration), new PyroWave streams fail.
- **The fix for the Share and Options buttons is now a setting of each device.** Turn on **Apple GameController Share and Options workaround** in the settings of the device that needs it, instead of for all of them. See [PlayStation Options at connection](NATIVE_CONTROLLERS.md#playstation-options-at-connection).
- **The Dashboard no longer shows "(record framed)" after PyroWave.** Pyroshine has sent PyroWave in one way only since 0.26.0, so the note said nothing.
- **Pixelforge v0.18.1.** Pyroshine's Vulkan Video encoder library is updated to Pixelforge v0.18.1 (by Hans Gaiser, with changes by @hypertxtc and @freender; fixes #48). AV1 streams now state the level that their size and frame rate need. Before, they always stated level 3.1, and Chrome refused AV1 above 720p. This applies to AMD and Intel GPUs, and to NVIDIA GPUs that encode through Vulkan. Pyroshine's own Pixelforge changes are carried forward.
- **HDR games look right on SDR devices** (Game Mode). When a game shows HDR and the device you stream to does not, bright skies, fire and lamps keep their color and detail instead of turning into white or yellow patches. Plain white is slightly less bright than before in such games. SDR games and HDR streams are unchanged.
- **A picture that stops moving gets sharp at once.** H.264, HEVC and AV1 streams sharpened a still picture by one step a second, so it stayed blurred for several seconds at low bitrates. The last picture is now sent again at the stream's frame rate for half a second.
- **Unpairing a device no longer ends another device's stream.** Pyroshine now knows which paired device a session belongs to, and ends it only when that device is unpaired.
- **Fewer lost pictures behind a slow network port** (H.264, HEVC and AV1; based on upstream Moonshine's, by Hans Gaiser). When a device loses several pictures in a short time, Pyroshine tries sending each picture's packets more slowly, which a slow port or adapter with little memory can take. It keeps doing so only if that helps; otherwise it goes back to full speed, so other kinds of loss get no lasting extra delay.
- **Profiles do not reach the services of the PC.** A game in a profile could end the desktop session of the PC through them, and read the hash of your password on this PC. Steam in a profile now shows its "no network" icon although it is online, because it cannot ask NetworkManager, and applications that need UPower, BlueZ, NetworkManager or logind do not get them there. Use the PC's own session for those. Profiles that you set up with `profile` before keep them.
- **Faster encoding with VA-API on AMD graphics cards** (H.264, HEVC and AV1 with `encoder = "vaapi"`). A Radeon RX 9070 XT now encodes a 4K HEVC picture in 3.5 instead of 9.4 ms, with the same quality and bitrate: Pyroshine asks Mesa's driver for low latency instead of low power. The default setting, **auto**, was already that fast on AMD.
- **Less delay with NVENC** (`encoder = "nvenc"`). Pyroshine now hands each picture to the encoder before it cleans up after the capture. On a GeForce RTX 3080 that saves about half a millisecond per picture.
- **Less work for the graphics card before encoding with VA-API and NVENC.** Pictures are no longer copied once more on their way to the encoder. That saves about 0.4 ms per 4K picture on a Radeon RX 9070 XT, and 0.1 to 0.3 ms at 1080p on Intel UHD 730 graphics, which use VA-API by default. HEVC 4:4:4 with VA-API is unchanged.
- **PyroWave keeps up when Pyroshine draws the picture itself**, for example with the Steam overlay open over a game that uses the whole graphics card. The encoder now queues right behind the drawing instead of behind the game's next pictures. In a test with an artificial load on an RX 9070 XT, 4K at 60 FPS reached 60 instead of 30 FPS, with half the delay.
- **PyroWave keeps its frame rate beside demanding games on AMD.** When a game used the whole graphics card, a PyroWave stream waited behind the game's pictures and often fell to half its frame rate. Pyroshine now encodes on the card's compute queue. In a test with an artificial load on an RX 9070 XT, a 4K stream at 120 FPS ran at 120 instead of 62 FPS with half the delay, and the load kept its speed; without such a load, each picture takes up to 0.6 ms longer to encode. `[stream.video].pyrowave_queue = "graphics"` brings the old behavior back. See [encoding and queues](PIPELINE_OPTIMIZATION.md#encoding-caches-and-queue-selection).
- **H.264, HEVC and AV1 pictures reach wired devices sooner.** Each picture is now sent at 80% of the slower connection's speed instead of at a few times the bitrate; in tests that saved about 3 ms for each picture of a 4K stream, and 1.6 ms at 1080p. It needs wired Ethernet at this PC and at the device in the same home network, and a current Nightjar whose receive buffer is at least 1 MiB. Linux devices often allow only 208 KiB (`net.core.rmem_max`) and then keep the old pace, as do Wi-Fi, VPN and other clients. If the device loses pictures at that speed, Pyroshine goes back to the old one; `pyrowave_pacing = "bitrate"` turns it off.
- **Pictures leave the PC a little earlier.** Pyroshine sends a picture in small groups of packets, and Linux ended each short wait between two groups about 0.05 ms late. These waits now end on time more often.
- **Steadier streams beside a game that uses the whole processor** (Linux 6.12 or later). The parts of Pyroshine that capture, encode and send the picture now wait less for a busy game, and so does your input. The game keeps its share of the processor, and there is nothing to set.
- **The deb and rpm packages suggest MangoHud**, which the optional [`mangohud` frame limiter](CONFIGURATION.md#frame_limit) needs. Nothing is installed by itself.
- **Smaller downloads.** The packages are compressed harder and contain less: about 14.6 MiB for the tarball and the Arch package (0.26.0: 15.8 and 16.0 MiB) and about 16.6 MiB for the deb and rpm packages (0.26.0: 16.6 and 17.1 MiB), with everything that this release adds. Without these changes they would have been 19.5 to 21 MiB. They install as before; the deb and rpm packages now use zstd, which `dpkg` and `rpm` of every supported system read. The PyroWave library no longer carries its symbol table (0.2 MiB less on disk).
- **The web interface loads faster.** Its files are now sent compressed, about a third of the size, and the browser no longer loads again what it already has. They also take about 0.9 MiB less room on disk. A directory of your own in `MOONSHINE_WEB_ROOT` works as before.
- **The tarball no longer contains the documents** (0.3 MiB less to download). The install script never used them. The links in the tarball's `README.md` and `CONTRIBUTING.md` open the documents of that release on GitHub.
- **The Nix package contains only the server**, like the other packages. `moonshine-bench` and four more developer tools are no longer in it; see [how to run them from a checkout](NIXOS.md#package-only-builds-and-development).

- **Pyroshine no longer needs PulseAudio's library** (`libpulse`), and the packages no longer install it. For the desktop's sound, Desktop Mode now talks to PipeWire or PulseAudio itself, through the sound server's socket on this PC. It no longer works with a sound server on another computer (`PULSE_SERVER=tcp:…`) and does not read PulseAudio's `client.conf`; with `[desktop].audio = false`, Desktop Mode leaves the sound alone.

### Deprecated

- **The Share and Options fix for all devices at once** (`stream.control.gamepad.moonlight_tvos_workaround`). It still works, for every device without a choice of its own. Turn it on for [each device that needs it](NATIVE_CONTROLLERS.md#playstation-options-at-connection) instead.
- **These go in 0.28.** The installer's `--linger` and `--no-linger` options, which Pyroshine does not need; the NixOS option `services.moonshine.uid`, which nothing reads any more; and `start-pyroshine.sh`, the start wrapper that the service has not used since 0.25.0. Remove them from your own scripts and configuration. Nothing changes in this release.

### Removed

- **Most D-Bus methods of the management interface.** Nothing in Pyroshine used them. This matters only if you call them from a script of your own, for example with `busctl`. What the methods did is on the web interface: use its page, or its API under `/api/v1/`, which needs the administrator's sign-in. Listing and revoking paired devices still works over D-Bus, with `GetClients` and `RevokeClient`: see [revoke a client](SECURITY_ADMINISTRATION.md#revoke-a-client). These methods of 0.26.0 are gone: `GetDesktop`, `AuthorizeDesktop`, `RestoreDesktop`, `Restart`, `RejectPairing`, `RenameClient`, `GetConfig`, `GetConfigSchema`, `ValidateConfig`, `SaveConfig`, `GetStats`, `GetEvents`, `RunHealthCheck`, `GetDiagnosticReport`, `GetLibrary`, `RescanLibrary` and `SetApplicationHidden`; and these signals: `PairingRequested`, `ClientsChanged`, `ConfigSaved`, `StatsUpdated`, `HealthChanged` and `LibraryChanged`. The `pyroshine` commands and the tray work as before, but restart Pyroshine after the update before you use `pyroshine pair`.
- **Settings that did nothing useful.** A configuration file that still has one keeps working: the setting is ignored, and the log names it. `compositor.virtual_connector_strategy` is gone, and `compositor.steam_mode` alone decides whether Steam chooses the focused window. `stream.video.log_frame_spikes` is gone; `log_stats` still logs how long the frames take. `management.web_root` is gone; the environment variable `MOONSHINE_WEB_ROOT` still does the same. `stream.video.encrypt` is no longer in the web interface, because **LAN encryption** replaced it, but a file with `encrypt = true` still encrypts as before. The environment variables `MOONSHINE_UPSCALE_SCALER`, `MOONSHINE_DISABLE_READY_LATCH` and `MOONSHINE_WAYLAND_DEBUG` have no effect any more.
- **PyroWave clients must announce the feature bit.** Until now Pyroshine also accepted a client that sent only the adaptive error correction attribute of Nonary's Moonlight fork (`pyrowaveAdaptiveFec`). Nightjar sends the bit (`pyrowaveFeatures`), and nothing changes for it, Moonlight or the browser. HDR streams to builds of Nonary's fork that send both keep their colors.
- **One log summary less for H.264, HEVC and AV1.** The debug log no longer has the line "Frame enqueue latency summary" every five seconds. "Video pipeline summary" already gives the average and the maximum of the same steps, and the Dashboard shows the median and the 95th percentile of each step while a stream runs. 99th percentiles are now only in the benchmark tool's reports, for the whole pipeline, the encoder and handing it a picture.

### Fixed

- **HEVC is offered only where the graphics card encodes it with the right brightness range.** Clients can ask for full or limited color range. Pyroshine now tests both for every kind of HEVC when it starts, also in HDR. It also refuses a request that does not say clearly which one it wants. See [GPU compatibility](GPU_COMPATIBILITY.md#how-profiles-are-probed).
- **The bitrate can be changed again after a short disconnect with PyroWave.** When a client came back to a running PyroWave stream with the same settings within a minute, every later change of the bitrate from the client's stream menu was refused, and so was each step of the automatic bitrate. Pyroshine also went on showing the bitrate of before the disconnect.
- **The security log is written.** Failed sign-ins to the web interface, lockouts, wrong profile PINs and every change made there are logged under `pyroshine::audit`, but the packaged service's log setting (`MOONSHINE_LOG=moonshine=info`) left these lines out. They are now written whatever the setting says about other parts; `pyroshine=off` in it turns them off.
- **Going back while a PIN is checked no longer ends in a wrong error.** Who typed the right PIN, went back at once and chose another profile read that the game did not start, while it ran in the first one. The number pad now waits for the check, which takes a moment.
- **The PC can go to sleep again after a stream.** A program that was started during a stream and stayed open, for example by a PC command or an Undo command, kept the PC from suspending until that program ended. Now only the stream itself does.
- **A game is no longer killed about ten seconds after you disconnect.** When Pyroshine had saved something while the game ran, most often that you chose another profile in the selection than the last time, the game could be killed about ten seconds after your device left, paused or not. The next stream then showed the selection of a profile and started the game anew instead of continuing it. At the same moment the tray and the `pyroshine` commands lost the server for a few seconds. The game's sandbox and the bus for the tray were tied to a thread of the server that ends when it has nothing to do; they are now tied to the server itself.
- **Profiles no longer download shared games again because of Proton.** When you forced a Proton version for a game in the PC's Steam and the game also has a Linux version, Steam in a profile chose the Linux version and downloaded the whole game. A profile's Steam now gets the PC's choice for each shared game, already before it starts for the first time. A choice that the player makes in the profile stays. See [the Proton version of a shared game](PROFILES.md#the-proton-version-of-a-shared-game).
- **Steam's Internet settings no longer fail in a profile.** The page showed "Something went wrong while displaying this content", because a profile had no system bus at all. A profile now has an empty system bus of its own. It still gets none of the PC's services, so the page has no networks to change.
- **Native Wayland games fill the picture after a live resize** (Game Mode). When a game's opaque picture fills the resized window and the shell buffer still has its previous size, Pyroshine uses the picture's size for scaling and pointer mapping. This also covers games with an opaque shell. If the game keeps its larger picture, the pointer can still reach the whole image. A cursor drawn by the client keeps its apparent size as the stream shrinks, and a confinement area that covers the scaled picture releases the local pointer.
- **A short lack of open files no longer ends Pyroshine and the game.** When Pyroshine had as many files and connections open as Linux allows it, the next request of any device stopped the whole service. It now tries again until the request can be served, and says so in the log.
- **Resetting a profile no longer deletes games that it should keep.** If Steam's list of libraries in the profile was damaged, for example by a power cut, a reset without the games also deleted the games in the profile's other libraries. It now stops before it changes anything, says which file it cannot read, and offers the reset together with the games.
- **Restoring a backup warns before it costs files or opens the PC to a device.** The page now names the profiles in use that would empty themselves again, and the devices that would get other profiles, or get or lose Desktop Mode. See [back up and restore](MANAGEMENT.md#back-up-and-restore-the-settings).
- **Copying a profile no longer waits for other programs.** At its end a copy waited until everything that any program was writing to the same disk was saved, such as a game's download. It now saves only its own files.
- **Resetting, deleting or copying a profile leaves other people's files alone.** With the folder for changed games outside your home folder, a program in another profile could have made a reset or delete remove files elsewhere on the PC. An interrupted copy could also delete a folder that had the new profile's name but was not its own.
- **PC commands can be saved in the web interface.** Adding or changing one under **Settings → General → PC commands** ended with "Internal error: the edited file does not reproduce the submitted configuration", and other changes in the same save were refused with it. A backup from a PC with other PC commands could not be restored either. Nothing was lost: `config.toml` stayed as it was. Your comments and the other settings in the file stay when you change a command.
- **Moonlight no longer drops frames that did arrive, on Wi-Fi and other networks that reorder packets** (from upstream Moonshine, by Hans Gaiser; found by @costrita). From about three minutes into a stream, error-correction packets carried a wrong time. After a packet arrived out of order, Moonlight then took later reordering for loss and dropped frames whose packets had all arrived. Every packet of a frame now carries the frame's time. This applies to every codec while error correction is on.
- **Play in the browser keeps large frames in browsers that renamed a setting** (from upstream Moonshine, by @hypertxtc). Browsers are renaming the setting for how many packets they keep. Where only the new name exists, the player's larger buffer was not set, and a large key frame could lose packets. The player now uses whichever name the browser has. While it waits for a key frame it also forgets frames that will not complete, so a long wait does not fill the memory. Firefox needs version 155 or later; see [play in the browser](MANAGEMENT.md#play-in-the-browser).
- **A full disk no longer locks out your devices.** When Pyroshine could not save a change, it refused every paired device until a restart, and you could not revoke one either. Choosing another profile while a game's download had filled the disk was enough. Now only that change fails, and everything else goes on as before. Pyroshine also starts on a full disk if it has nothing to save. Only when the disk fails at the very end of saving a change to your devices or their access are they still refused until a restart, because it is then unclear what was saved. See [durable trust](SECURITY_ADMINISTRATION.md#durable-trust-and-migration).
- **Profiles survive a full disk after a downgrade.** When an older Pyroshine had run and you came back to this version with a full disk, the names, PINs and devices of all profiles could be lost. They now stay until there is space.
- **A power cut right after a profile was emptied, reset or deleted no longer brings its files back.** The next visitor could have found the files of the one before, or a deleted profile could have returned without its PIN.
- **Non-Steam games in Steam show when you last played them** in Nightjar (based on upstream Moonshine's, by @freender). They showed only how long they were played, so they were missing from lists sorted by the last play. See [play times](APPLICATION_CATALOG.md#play-times-and-collections).
- **Right colors in Moonlight on Apple TV** (H.264, HEVC and AV1; based on upstream Moonshine's, by @freender). Moonlight on Apple TV asks for pictures in Rec.601 colors. Pyroshine always sent Rec.709, so the picture there was darker and its colors were off. Pyroshine now encodes the colors a device asks for, as Sunshine does, with Vulkan Video, VA-API and NVENC, and the stream says which ones it has. Nightjar asks for Rec.709 and sees no change; PyroWave and playing in the browser stay Rec.709. See [color range and SDR matrix](CLIENT_INTEGRATION.md#color-range-and-sdr-matrix).
- **The web interface works after a restart of the PC when it uses a VPN's address.** With an `address` such as Tailscale's under `[management]`, Pyroshine often started before the VPN had connected and then left the web interface off, so the tray opened a page that did not load until the service was restarted. The interface can now be reached as soon as the address is there.
- **Streams start on a PC that runs Docker or other containers.** Pyroshine also announced itself on the internal networks of Docker, Podman and virtual machines. Nightjar or Moonlight on the same PC could pick that address, and then the game started but the stream did not ("the host refused the control stream connection"). These networks are no longer announced. A client that already saved such an address, often one that starts with `172.`, keeps it: choose the PC's own address there once.
- **Discovery finds the PC on networks that come up after Pyroshine starts**, such as Wi-Fi that connects late.
- **AV1 avoids two known hangs on AMD integrated graphics.** Other projects report that AV1 can hang the video engine there, which ends the stream. On the Radeon 780M and its siblings, a constant bitrate causes it, so Pyroshine now encodes AV1 at a variable one, at slightly lower quality. On the Radeon 8050S and 8060S and on Strix Point, VA-API causes it, so AV1 is offered through Vulkan only, the default. Not tested on these GPUs yet. Radeon graphics cards are unchanged. See [GPU limits](GPU_COMPATIBILITY.md#device-and-driver-limits).
- **The network round trip in the web interface is right.** With Nightjar it often stayed at around 300 ms for a whole stream on a fast home network, because the host hardly ever measured it and showed a starting guess instead. It is now measured about twice a second and shown as measured. Sessions already in the history keep their old values.
- **Controllers that connect while a game runs are ready when the game sees them.** Inside Steam's runtime, a game that opened a controller at once could find an empty file and then never see the controller. (From upstream Moonshine, by Ryan Bateman, Joshua Ferguson and Hans Gaiser.)
- **Controllers work in Game Mode in containers and on kernels such as Unraid's.** In a container with its own network, many controllers never reached the game, and unplugged ones stayed behind. Pyroshine now looks at `/dev` itself instead of waiting for udev's messages, finds Steam's runtime without a kernel option that Unraid leaves out, and gives the sandbox the real `/dev/uinput` when the kernel has no CUSE. Two servers on one computer no longer take each other's controllers. (From upstream Moonshine, by @Gunnm92, Joshua Ferguson and Hans Gaiser.)
- **No black pictures from compressed game images** (AMD GPUs older than the RX 9000 series with Mesa 26.3 or later; H.264, HEVC and AV1). Pyroshine let the driver discard a game's picture when it started to read it. PyroWave was not affected. (Same cause as in upstream Moonshine, found by Hans Gaiser.)
- **`host_gamepads` no longer counts another session's virtual controller as one of this PC's own.**
- **Programs that send a notification no longer hang for minutes.** With KDE Plasma installed, programs such as Heroic waited for a desktop that is not there. (From upstream Moonshine, by Hans Gaiser.)
- **Playing in the browser no longer drops frames every 10 seconds at high bitrates.** (From upstream Moonshine, by Hans Gaiser.)
- **The service waits five seconds before it restarts**, so a graphics driver that loads late at boot does not use up its attempts. (From upstream Moonshine, by @repparw.)
- **You hear of a new version also when no page was open during the daily check.** The badge on **Settings** and the entry under the bell appeared only if the web interface was open at that moment. They now show whenever you open it, and go at once when you select **Don't remind me** or change the release channel.
- **The Updates page shows the right steps for more installations.** Fedora Atomic gets `rpm-ostree` instead of `dnf`, an Arch package that you installed from a file gets `pacman -U`, and `pyroshine-bin` gets `pyroshine-prerelease-bin` when the new version is a prerelease. Where Pyroshine cannot tell how it was installed, for example on openSUSE, it shows general steps instead of a command that fails. A prerelease is no longer called the newest stable release.
- **The packages install every library that Pyroshine needs.** The deb, rpm and Arch packages did not name `libX11`, `libXRes` and `libEGL`, and the Nix package did not find the first two. Without `libXRes`, Steam's window switcher could miss windows or show them under another game, and the log did not say why. It now does.
- **Pyroshine's entry in the application menu has its icon on every installation.** The install script's portable method (SteamOS and distributions without a package) and the Nix package installed the entry without the icons. Both now also install the license files.
- **The health check no longer warns about sleep when `inhibit_sleep` is off.** (From upstream Moonshine, by @Gunnm92.)
- **NixOS: `openFirewall` also opens the microphone and discovery ports**, and the web interface's when other computers may use it. (Based on upstream Moonshine's, by Sandro and Hans Gaiser.)
- **GameStream HTTPS requires a client certificate.** Pyroshine checks current pairing trust for HTTPS discovery and pairing confirmation. Initial discovery and PIN pairing still start over HTTP. See [GameStream client authentication](SECURITY_ADMINISTRATION.md#gamestream-client-authentication).
- **New host certificates identify the streaming server as a TLS leaf.** Existing certificates stay in use, so previously paired clients keep trusting the same host identity.
- **Nightjar's statistics and automatic error correction no longer stop after a few minutes.** Pyroshine ignored a client's clock probes and reports about lost video after the first 1,023 of them in a stream.
- **Automatic error correction no longer costs quality on a clean link.** With `fec_mode = "auto"`, H.264, HEVC and AV1 streams gave up the highest possible share (25%) from the start, on top of the share in use.
- **Copy and paste between Game Mode applications.** Wayland applications were never told what is on the clipboard, and X11 and Wayland ones did not share it.
- **Two devices no longer fight over a stream.** A device whose stream another one took over saw only a broken connection, so it could reconnect and take the stream back. It is now told that its stream ended.
- **Pens work again in Game Mode.** Since 0.16, no program received pen or stylus input from a client, because the pen was never announced to programs. A stroke is now also one contact, not a new one for every movement.
- **The mouse pointer changes its image when it should.** A game or launcher that changed its pointer, for example to a hand or a text cursor, could keep showing the previous one in the stream until it hid the pointer once. XWayland waits to be told that the previous image was shown, and Pyroshine never told it.
- **A device can be kept from ending another device's session.** Any paired device could quit, replace or take over the session of another one, or end it by unpairing itself. Turn off **Use other devices' sessions** for a device to prevent that.
- **A very short connection no longer leaves the wrong timer running.** When a device connected and was gone again at once, Desktop Mode could restore the desktop too early or too late, and a game could keep running although it should end some time after a disconnect.
- **A repeated PyroWave picture no longer counts as a slow encode.** When a client asks for a picture while the screen stands still, the last one is sent again. The pipeline times then repeated the first one's import and encode times.
- **A graphics card that stops during a stream no longer leaves the session stuck** (H.264, HEVC and AV1). When it does not finish a picture within five seconds, the stream now ends and says why, and a new one can start as soon as the driver works again. Before, Pyroshine could wait without end, and freed memory that the graphics card was still using.
- **NVENC streams stop with a clear message when the driver does not give a picture's memory back** (NVIDIA GPUs that encode through NVENC). Pyroshine carried on and could use that memory again while the encoder still read it.
- **Packets lost in the PC's network queue are counted correctly.** Giving the network interface another queue during a stream, as Pyroshine's own warning suggests, added about four billion lost packets to the statistics. The losses of the rest of a stream were not counted after one failed reading, and never for IPv4 clients with `address = "::"`.
- **Video packets leave in small groups on every PC.** Where Linux cannot hand several packets to the network at once (UDP GSO), Pyroshine sent up to 46 of them in a row instead of 16, which a slow network port may drop. All other PCs already sent 16.
- **Play in the browser follows the error correction mode.** With `fec_mode = "off"` a browser stream still carried repair packets, and with `auto` their share was taken off the picture's bitrate twice. Now `off` sends none, and `auto` uses its starting percentage for the whole stream, because a browser does not report losses. The default (`fixed`, 20 %) is unchanged.
- **Sound no longer stops when the network is too slow for the picture** (Play in the browser). While a picture waited for the network, up to half a second, sound, the microphone and the browser's requests waited too. They now go on, and a stream that ends meanwhile ends at once.
- **The dashboard and history show what a browser stream really sent.** Every picture counted as one sent packet, also when it was dropped on the way. Now the packets, their size with error correction, dropped packets and the time spent waiting for the network are counted, as for other clients.
- **Programs that play 24-bit sound are no longer almost silent** (Game Mode). Sound in the packed 24-bit format was 256 times too quiet. It is now as loud as the same sound in any other format.
- **No more silence after a program shrinks its sound buffer** (Game Mode). A program that made its buffer smaller before its sound had started could stay silent for good, because Pyroshine went on waiting for more sound than the new buffer holds.
- **Hiding a game works after a failed attempt.** When the choice could not be saved, for example because the disk was full, trying again reported success but the game stayed in the list. A choice that cannot be saved is now refused as a whole, also when a newer Pyroshine wrote the file, and the next attempt works.
- **Games on a drive that is gone leave the list after seven days**, as documented, also when Pyroshine runs all that time. Until now they stayed until a restart or a rescan. They come back with the drive.
- **The guide says what playing in the browser needs from another device.** An SSH tunnel carries the web interface but not the stream, which needs UDP to the PC, so **Play** fails through it. Open the page over HTTPS instead. See [play in the browser](MANAGEMENT.md#play-in-the-browser).
- **Unsaved settings survive a lost connection.** When a phone locked or the network dropped for a moment, the **Settings** page threw away everything you had not saved. It now keeps your changes, and says so if the settings were changed somewhere else in the meantime. The page also no longer reads the settings over and over after you saved, edited `config.toml` by hand and came back to it.
- **Session history shows every session after the clock was corrected.** When the PC's clock went back between sessions, **Show older sessions** left some out and repeated others.
- **A session that ends is no longer shown as running** in a session history that was open meanwhile, also when the page lost its connection for a while. Until now it stayed so until you refreshed the page.
- **Changing the release channel during an update check** no longer offers a prerelease to somebody who just chose stable releases, or the other way round.
- **A Steam scanner with a profile lists that profile's games.** A scanner with `profile` listed the games of the PC's own Steam, because the profile's Steam names its library folder by the same path.
- **The picture comes back when the graphics card's video encoder stops working** (H.264, HEVC and AV1). After the driver reset the video engine, as seen on Intel graphics, the stream stayed without a picture for minutes, and reconnecting did not help. Pyroshine now creates a new encoder after two to three seconds, and the client goes on without reconnecting. If new ones keep failing for about half a minute, the stream ends and says why.
- **PyroWave slows down for a slower port on the way.** When a 1 Gb/s switch or adapter lies between a PC and a device that are both faster, it dropped a large part of every picture. The same happened after raising the bitrate above the one that Nightjar's pace calibration was made with. Pyroshine now finds out from the losses how fast the slower port is, and sends pictures just below that speed. Pictures then arrive a little later, but whole. Scattered loss, as on Wi-Fi, does not slow the stream. See [PyroWave behind a slower switch](TIPS.md#pyrowave-behind-a-slower-switch-or-adapter).
- **A stream that cannot start says why.** When the sound could not be set up, the message always blamed another program using the port. It now does so only when that is the reason.
- **What a game leaves behind cannot keep the next one from starting.** An application could change the folder with the stream's sound connection so that no later game started until Pyroshine was restarted. Each stream now has a folder of its own, which goes away with it.
- **A game starts also when a program with an X server ends at that moment** (Game Mode). The launch could fail with "The sandbox's init did not start".
- **The health check finds a bubblewrap that is too old.** Without Ubuntu 24.04's security updates no application could start, and the check found nothing wrong. It now says to update the package.
- **A packet lost while your device connects no longer blocks its controls.** When the network lost one certain packet at the start of a stream, Pyroshine threw away the first control messages of the device but confirmed them. The device then never sent them again, and later messages could wait for the rest of the stream. (Fixed in tokio-enet 0.3.1, by Hans Gaiser.)
- **A device that may not control a stream is told so at once.** Pyroshine closed such a connection without a word, so the device waited until it gave up by itself.
- **Rumble, HDR and other messages to your device no longer arrive five seconds late on a lossy network.** When the network lost such a message, Pyroshine sent it again only after five seconds, and everything behind it waited, so a controller could keep rumbling that long. A lost message now goes out again after about one round trip.
- **Mouse, keyboard and controller react faster when you play in the browser.** Pyroshine took in the browser's input only between two looks at another connection, up to two milliseconds apart. It now takes it in as it comes.
- **Input works after a paused game is continued in the browser.** When a game was paused and you started it again on the **Play** page, it ran but ignored your mouse, keyboard and controller.
- **Buttons and sticks of a controller change together.** When you pressed a button and moved a stick at the same moment, games got the button first, with the old position of the stick and triggers. They now get both in one report.
- **Pairing a device, changing its permissions or signing in to the web interface is less likely to disturb a running stream.** On a busy disk, mouse, keyboard and controller could stop until such a change was written.
- **Desktop Mode keeps streaming when a game uses the whole graphics card.** When the desktop's picture took longer to draw than the time until the next one, Pyroshine dropped each picture for the next, and the stream could stand still. At a high refresh rate it could also fail to start while something moved on the desktop. It now waits for the picture that it needs, and its delay is no longer counted twice in the statistics.
- **Steadier frame rate in Desktop Mode on desktops that paint only when asked**, as newer GNOME versions can. When the desktop asked for its next picture early, Pyroshine could answer late, which lowered the frame rate and made it uneven.
- **The picture recovers one frame sooner after lost packets** (H.264, HEVC and AV1). When a device reported a lost picture, Pyroshine often sent one more picture that the device could not show before the one that repairs the stream. The very next picture now repairs it, also when nothing moves on the screen.
- **Smoother VRR streams of games below the stream's frame rate** (Game Mode, clients that use VRR). While the mouse pointer moved, Pyroshine sent an extra picture just before nearly every frame of a game running at, for example, 100 FPS on a 120 FPS stream. The game's own frame then had to wait, and the stream carried twice as many pictures. The pointer now moves with the game's frames.
- **Video packets carry their priority mark.** When a client asks for it, Pyroshine marks video packets so that Wi-Fi and routers can send them before downloads. Since packets are sent in groups, nearly all of them left without the mark; sound was not affected.
- **Streaming works over any address of the PC.** When a PC had several addresses in one network, for example a fixed one and one from the router, or a cable and Wi-Fi, Pyroshine always answered from the first. Nightjar showed no picture when it was connected to another one. Video, sound and controls now come from the address that the device connected to.
- **A session survives a moment without network.** When the PC lost its network for a second, Pyroshine ended the session and the game with it. Now the stream goes on, or can be resumed.
- **A reset of the graphics card no longer ends Pyroshine itself.** With an AMD card the whole service ended if the reset came while Pyroshine composed the picture. Now only the session ends, and the web interface goes on.
- **Pyroshine restarts after a session that could not stop.** When a part of Pyroshine hung in the graphics driver, the service gave up on the session after some minutes, as intended, but then waited for that driver again and did not end by itself. Now it ends at once, and systemd starts it again.
- **Many windows at once no longer freeze a Game Mode session.** When X11 programs, such as Steam or Windows games, opened dozens of windows at once, the picture could stand still for many seconds. Hundreds now take less than a second.
- **PC commands and application overrides can be added by hand to a new `config.toml`.** The file that Pyroshine creates at its first start had `command = []` and `application_override = []` in it. A `[[stream.control.command]]` or `[[application_override]]` table added as the guides show then defined the list a second time, and Pyroshine could not read the file. A new file no longer has the empty lists. In a file that has them, remove the line before you add a table, or use the web interface.
- **NixOS: the service's capability no longer reaches games, and no longer keeps them from starting.** The NixOS service gives Pyroshine `CAP_SYS_NICE`, for the GPU's priority, in a way that passes it on to every program that Pyroshine starts. bubblewrap refuses to start with any capability, so an application in the sandbox could fail to start, and PC commands ran with more than your account has. Pyroshine now keeps the capability to itself, also after **Restart** in the web interface.

### Security

- **A program on the PC can no longer cut Pyroshine off from D-Bus.** The library that Pyroshine uses for D-Bus (`zbus` 5.19.2, `zvariant` 5.15.2) had three published faults: one unusual message could end its connection to a bus, use up its memory, or stop it with an error. Pyroshine uses D-Bus for the tray, the `pyroshine` commands, sleep and shutdown, and Desktop Mode. Any program that can reach the same bus could send such a message, also a game in the Main profile.
- **A game can no longer get at other devices of the PC through the way it gets controllers.** When you connect a controller during a game, Pyroshine adds it to the game's sandbox. A program there could interfere with that and be given another device that your account may use. Pyroshine now makes sure that it adds the controller itself, and adds it in the right place.
- **The PIN of a profile also protects a game that runs in it.** Any device with the Main profile, as every newly paired one has, could continue a session in a profile with a PIN without being asked for it. Now only the devices of that profile and the device that started the session can, and the **Play** page only what was started there. A device with the Main profile can still end such a session, so nobody blocks the PC by leaving a game running. See [protect a profile with a PIN](MANAGEMENT.md#protect-a-profile-with-a-pin).
- **The Main profile keeps its PIN while there are other profiles.** Deleting a profile, or a copy of one that failed, could remove it without a word when the profiles that were left came from an earlier version and had never been changed.
- **A program in a profile can no longer reach folders outside of its profile through a link that it leaves behind.** A link in the place of one of the profile's own folders could show the next game in that profile a folder that the profile does not see otherwise. Such a start now fails with a message that names the folder. Pyroshine also refuses a [`layers_dir`](CONFIGURATION.md#profiles) in the folder with the profiles' home folders, where a profile could change files that only Pyroshine may change.
- **Updated libraries with published security notices.** The libraries that check TLS certificates, read JSON, web addresses and databases, help with encryption and run Pyroshine's network tasks are now at fixed versions. No way to use these problems against Pyroshine is known.
- **Other programs cannot take over a stream's input.** A program of the same account on the PC could take the control connection of a running stream, which cut off its keyboard, mouse and controllers.
- **A paired device can no longer put off its own removal.** With a request to Nightjar's native API that it never finished, a device kept **Revoke** waiting and stayed paired. Meanwhile no device could start, resume or quit a game. A lost connection could do the same by accident. Removing a device no longer waits for such a request, and the request ends after 30 seconds.
- **A game or program on this PC can no longer unpair your devices.** Any program could send `POST /unpair` to Pyroshine's HTTP port, which removed every Moonlight device at once and ended the stream. That request is gone. To remove a device, use **Clients → Revoke** in the web interface, or [the command for a terminal](SECURITY_ADMINISTRATION.md#revoke-a-client).
- **A device that is not paired can no longer end your session.** One connection request that Pyroshine could not answer, sent by any device on the network, ended the running session and the game with it. Such requests are now ignored.
- **Closing Pyroshine's connection to the game's X server, or a crash of that X server, no longer ends Pyroshine.** Any X11 program could close that connection. The whole service then ended, with the web interface and the game. Now only that session ends.
- **Windows nested without end no longer crash or freeze Pyroshine.** A Wayland program could put thousands of surfaces or menus into each other, or a menu on itself. The service then crashed, or never answered again and restarted when you ended the session. Such a program is now disconnected.
- **A program with a huge number of surfaces no longer freezes Pyroshine.** One that opens more than 8,192 at once is disconnected, and a surface's outline is ignored if it has more than 1,024 pieces.
- **A pointer image of absurd size no longer takes gigabytes of memory, or hours.** Pyroshine copied and scaled it, whatever size a program gave it. Images above 4 million pixels are now drawn by the GPU. When Nightjar draws the pointer, it shows its usual arrow for an image with a side above 2,048 pixels.
- **What a program can make Pyroshine hold for its sound is limited.** Nothing limited its connections and streams, and what Pyroshine kept for them added up to many gigabytes. There may now be 128 connections and 256 streams at once. PulseAudio itself takes 64 connections.
- **A program can no longer use up Pyroshine's memory and open files so easily** (Game Mode). All programs together can now make it keep at most 256 MiB of sound, and a sandbox can have `/dev/uinput` open 128 times. At most 16 pastes wait for an X11 program that does not answer. X11 programs get up to 64 MiB of one copy from a Wayland program, and 2 GiB in all from other programs and your device during a session. A program that makes the same window twice is disconnected.
- **A game can no longer put the PC to sleep, turn it off or restart it with a keyboard of its own.** Programs in the sandbox, Steam Input above all, make keyboards and other input devices. One with a power, sleep or restart key, or a lid switch, was read by the system like the PC's own power button. Such a device now comes without those keys and switches and without the SysRq key, which the kernel reads for its emergency commands, and the system no longer reads the stream's devices for them. Print Screen still reaches the game in Game Mode. On a PC whose screen shows a text console, Ctrl+Alt+Del from such a keyboard still restarts the PC; [the sandbox's settings](CONFIGURATION.md#sandbox) say how to turn that off.
- **Other programs can no longer read what you type on a Bluetooth keyboard.** Pyroshine's device rule opened the raw device of each of its own controllers to your account and to the `input` group, but it matched every device of that kind, and the kernel makes Bluetooth LE keyboards and mice the same way. The rule now matches Pyroshine's controllers only. For a keyboard that is connected during the update, this holds once it connects again or the PC restarts.
- **A game in the sandbox no longer sees the raw devices of the PC's keyboards and mice.** Where your account may open them (some keyboard and mouse software arranges that), a program in the sandbox could read every key typed at the PC. Controllers are shown as before, and a device that you name under `devices` in the sandbox's settings is shown whatever it is.

## [v0.26.0] - 2026-12-22

### Removed

- **Pyrolight and PyroDeck are no longer supported; Nightjar is Pyroshine's client.** Both projects are archived. Pyroshine now speaks PyroWave only in the record-framed form Nightjar and other Nonary-derived clients use, and drops everything only Pyrolight or PyroDeck used:
  - native wire-v1 PyroWave and its DESCRIBE attributes (`x-ss-pyrowave.version`, `dialects`, `announceFormat`, `fecBlocks`, `linkMbps`), the 16-block FEC layout, `bitStreamFormat` 16 and 100, and the upstream-reserved PyroWave capability bits;
  - UDP bandwidth calibration (`/pyroshine-udp-probe`, `PyroshineUdpProbe*` in `/serverinfo`) and the `moonshine-udp-probe` tool; Nightjar's HTTPS bandwidth probe stays;
  - the requested audio quality (`x-moonshine-audio.quality`), the explicit bit depth (`x-moonshine-video[0].bitDepth`) and conditional `/cancel?expectedAppId=` (`PyroshineConditionalCancel`);
  - PyroDeck's launcher identities (`<PyroshineSource>` in `/applist`, `PyroshineAppSources`) and `PyroshineGameState` in `/serverinfo`; the dashboard still shows Steam's game state.

  The benchmark tool frames PyroWave as Nightjar does; `--pyrowave-record` and `--pyrowave-fec-blocks-extended` are gone. Pyrolight 6.x can no longer stream PyroWave from this release; its H.264, HEVC and AV1 streams work as from any Moonlight client.

### Added

- **Sony USB and Bluetooth profiles.** Choose the host-side HID transport for DUALSHOCK 4, DualSense and DualSense Edge globally or per game. Bluetooth remains the default.
- **Hide files from applications, and give them longer to exit** (from upstream Moonshine, by Joshua Ferguson). `hide` in the `[sandbox]` table lists files and folders that applications must not see, such as Pyroshine's private key and the list of paired clients: in the sandbox a folder is empty and a file cannot be opened. `stop_timeout_secs` (5 seconds by default, up to 30) is how long applications get to exit when a stream stops, for games that save when they exit. Both are under Settings → Games & desktop → Sandbox. See [`[sandbox]`](CONFIGURATION.md#sandbox).
- **Frames timed to Nightjar's screen (display phase lock).** In Game Mode, Pyroshine now takes Nightjar's phase lock reports and moves its capture timing so each frame reaches the client just before the display refreshes, at the display's exact rate (59.94 Hz included). Frames no longer drift through the refresh, waiting up to a whole refresh or being replaced before they are shown. It applies when Nightjar paces with V-Sync, and in split screen, with VRR too: the side beside the one that presents is timed to that side's frames, so both PCs' pictures go out together. A game slower than the stream is never held back. Desktop Mode keeps its own timing. See [display phase lock](PIPELINE_OPTIMIZATION.md#display-phase-lock).
- **Nightjar uses VRR capture and stops warning about a missing virtual display** (from upstream Moonshine, by Hans Gaiser). `/serverinfo` now reports each session's display as a virtual display, which it is: Game Mode gives every session its own output at the client's size and rate. Nightjar with its VRR setting on now asks for presentation-driven capture, so a game that does not run at exactly the stream rate keeps its own frame timing, and Nightjar no longer shows "virtual display unavailable" when its virtual display setting is on. HDR is offered on it when the GPU encodes 10-bit video.
- **Nightjar gets native controller models.** Pyroshine now accepts the controller identity Nightjar sends before each controller connects, and picks the matching virtual pad from it: Xbox Elite, classic Steam Controller, Steam Deck, the 2026 Steam Controller, DualSense Edge, DualSense and DUALSHOCK 4. `emulation` settings other than `auto` still win. See [native controllers](NATIVE_CONTROLLERS.md#client-identification).
- **Choose the virtual controller per game, and use a controller touchpad as a mouse.** Every virtual model (Xbox, Xbox Elite, DUALSHOCK 4, DualSense, DualSense Edge, Switch Pro, both Steam Controllers and Steam Deck) can be selected for all games or for one manual or discovered game, and Auto gets separate fallbacks for a generic Xbox or PlayStation controller. In Game Mode, a controller touchpad can move the pointer, click, drag, right-click and scroll, instead of or as well as reaching the game; holding Share, Options or both stick buttons for half a second switches between the two. Moonlight on Apple TV can get a correction for its stuck Share and Options buttons (`moonlight_tvos_workaround`, off by default). See [native controllers](NATIVE_CONTROLLERS.md#use-a-controller-touchpad-as-a-mouse) and [`[stream.control.gamepad]`](CONFIGURATION.md#streamcontrolgamepad). Contributed by [@ste94pz](https://github.com/ste94pz).

### Changed

- **NixOS: name the `main` branch in your flake input.** New work is now merged into `dev`, the repository's default branch, so `github:karsyboy/pyroshine` follows untested builds. Use `github:karsyboy/pyroshine/main` for stable releases. See [NixOS](NIXOS.md#install-and-configure).
- **Pixelforge v0.16.0.** Pyroshine's Vulkan Video encoder library is updated to Pixelforge v0.16.0 (by Hans Gaiser; fixes #36). H.264 and HEVC streams now carry their frame rate, so decoders that take it from the stream, such as LG webOS TVs, no longer drop frames above 60 FPS. It also limits H.264 reference marking per slice and waits for the GPU to go idle before it destroys a device. Pyroshine's own Pixelforge changes are carried forward.
- **Nightjar's wired link speed paces PyroWave.** On a wired network, Nightjar's frames are now sent at the link's burst share instead of being spread across the bitrate window. A client that reports a wireless route keeps bitrate pacing. See [transport pacing](PYROWAVE.md#transport-pacing-and-diagnostics).

### Fixed

- **Steam fills the picture in Nightjar's split screen.** On a stream narrower or shorter than 1280x800, such as half of a 1080p screen (960x1080 or 1920x540) or 720p, Steam kept its 1280x800 startup size and was scaled down with black bars beside it. Steam now takes the stream's size from the start and after a resume. Games set above the stream's resolution are still shown whole.
- **A game that just closed starts again instead of failing to resume.** When a client asked to resume and nothing was running any more, or the session was ending, Pyroshine answered "Failed to update session keys" (400), which clients could not tell from a real failure. It now answers "No running app to resume" (503) as other GameStream hosts do, and a client that launches the game instead can reuse its session key. See [client integration](CLIENT_INTEGRATION.md#resuming-when-nothing-runs).
- **The controller type chosen in Nightjar takes effect.** Pyroshine replaced it with the type of the physical controller, so a DualSense set to Xbox in **Emulated controller** or **Connect as** still appeared as a DualSense. It now names the exact model only when the client leaves the type alone.
- **A failed control connection is reported as such.** The status page could name input handling instead, because the input thread ends with it.
- **Controller hotplug in Game Mode.** The sandbox publishes HID device names after mounting the devices so Wine can read their native HID descriptors on discovery.
- **Surround sound on clients with their own Opus layout, such as LG webOS TVs.** Pyroshine now encodes 5.1 and 7.1 with the layout a client asks for in `surroundParams` and advertises it, instead of only recording it for launch scripts (from upstream Moonshine, by Ulises Britos). It applies per connection, so a client that resumes the session with another layout gets its own.
- **The sandbox starts when Pyroshine cannot see all of `/dev`.** Under a mandatory access control policy that confines Pyroshine, as in a container, one `/dev` entry it could not look up stopped every application from starting ("Can't get type of source /dev/autofs"). Such entries are now left out (from upstream Moonshine, by Joshua Ferguson).
- **Nightjar's high-bitrate PyroWave frames keep FEC.** A record-framed PyroWave frame too large for any protected four-block layout (from about 560 Mb/s at 60 FPS) was sent without parity. Its critical prefix, which a client needs to show the frame at all, now keeps the requested parity, as Nightjar expects; a lost detail packet then costs detail instead of the frame. See [FEC policy](PYROWAVE.md#fec-policy).
- **Nightjar no longer retries box art for apps that have none.** `/appasset` answered 400 for an app without artwork and for an unknown app, which Nightjar retried about every 30 seconds and never replaced with its own covers. Both now answer 404.
- **Touchpad movement from Moonlight no longer stops after a two-finger gesture.** The control stream dropped every one-finger movement that followed a two-finger one, because it did not restart its numbering after each controller report as ENet does. Pyroshine now carries a patched tokio-enet. Contributed by [@ste94pz](https://github.com/ste94pz).
- **Game Mode controller touchpads no longer move the host desktop's pointer.** The packaged udev rule tells the desktop's libinput to ignore the stream's virtual controllers. Contributed by [@ste94pz](https://github.com/ste94pz).

## [v0.25.1] - 2026-12-17

### Added

- **Desktop Mode uses the desktop's own GPU and encoder.** On a host with several GPUs, Desktop Mode now captures, converts and encodes on the GPU the desktop runs on, whichever GPU Game Mode uses. It finds that GPU by itself and checks what it can encode each time a desktop stream starts. `[desktop] gpu` names the GPU where that does not work, and `[desktop] encoder` chooses Vulkan Video, VA-API or NVENC for Desktop Mode alone; both are in **Settings** under Desktop Mode. `stream.video.encoder` now applies to Game Mode only. A host with several GPUs whose desktop does not announce its GPU needs `desktop.gpu`. See [Desktop Mode](DESKTOP_MODE.md#gpu-and-codec-selection). Contributed by [@ste94pz](https://github.com/ste94pz).

### Changed

- **Your monitors stay on until a desktop stream really starts.** Desktop Mode prepares its virtual display when the client launches it, and turns the monitors off and moves the sound only once the client's video format is accepted. A client that asks for a codec the desktop's GPU cannot encode is refused before the monitors are turned off. Contributed by [@ste94pz](https://github.com/ste94pz).

### Fixed

- **The browser gets a codec that the desktop's GPU encodes.** The Play page chose the codec of a Desktop Mode stream from Game Mode's GPU, which failed when the two differ. It now chooses after the desktop's GPU was checked, and a launch that finds no codec restores the desktop. Contributed by [@ste94pz](https://github.com/ste94pz).
- **GNOME restores the monitors more reliably after Desktop Mode.** The virtual display is now closed before the saved layout is applied, with a monitor already on, because disabling it through GNOME's display settings could crash GNOME Shell. Changing the stream's resolution works the same way. Contributed by [@ste94pz](https://github.com/ste94pz).
- **Desktop Mode no longer ends when the desktop sends an update without a picture**, such as a moved cursor on GNOME. Contributed by [@ste94pz](https://github.com/ste94pz).
- **Desktop Mode streams are not announced as HDR.** When a client asked for HDR, the stream was signalled as HDR before its first picture, although the desktop is captured in SDR. Contributed by [@ste94pz](https://github.com/ste94pz).
- **The dashboard shows the desktop's GPU during a Desktop Mode stream**, with that GPU's encoder and readings, instead of Game Mode's. Contributed by [@ste94pz](https://github.com/ste94pz).

## [v0.25.0] - 2026-12-16

First stable 0.25 release; it collects the changes from v0.25.0-prerelease.1 and v0.25.0-prerelease.2 and adds the reorganized Settings page, clearer failure reasons and the restructured server code.

Checked on an AMD Radeon RX 9070 XT with the hardware tests, 20 session and 20 reconnect cycles, and Pyrolight streams of PyroWave, HEVC, H.264 and AV1. The restructured code was also checked on an NVIDIA RTX 3080 and an Intel UHD 730 shortly before the release.

### Added

- **Search in Settings.** It finds settings in every section by name, description or `config.toml` key, including advanced ones.
- **Reset a setting to its default.** Settings that differ from their default show it, with a **Reset** button.
- **Opus encoder complexity is configurable.** `[stream.audio] opus_complexity` (0 to 10, default 10) trades audio encoding CPU for quality; lower values use less host CPU. See [Configuration](CONFIGURATION.md). Contributed by [@mjc](https://github.com/mjc).

### Changed

- **Settings are easier to find.** The web interface has grouped side tabs for them: Streaming, Games & desktop, Access and Server. HDR and the GPU are now under **Video**, the frame limit and sandbox under **Game Mode**, error correction under **Connection quality**, and the keyboard layout beside the controllers. Settings that have no effect with the current choices are hidden, encryption is chosen by name instead of by number, and every section has its own link. `config.toml` is unchanged.
- **Refused streams say why.** When Pyroshine cannot apply or start a client's stream, the dashboard and the log name the reason, for example that another change of the session is in progress or that the host could not apply HDR, instead of only pointing to the log.
- **Configuration and startup problems are reported with their cause.** A `config.toml` that cannot be read or parsed now names the file and the error; before, the server only printed `Error: ()` unless logging was raised. The same goes for the TLS certificate, the trust state and the web server's address.
- **Failures name the step that went wrong.** An application whose sandbox cannot be set up, a pairing PIN that is refused, and a stream whose audio, video or control part cannot start now come with the reason, in the dashboard where one is shown and once in the log.
- **The server's code is organized into smaller modules**, with separate stages for configuration, stream negotiation, capture, encoding, packet transport, audio and input. Settings, files, protocols and the command line are unchanged.
- **PyroWave encoding uses less GPU time and memory.** The encoder now does its wavelet transform and quantization in one pass, and at native resolution converts RGB to YCbCr in the same pass, including the cursor and overlay layers. Scaled streams still convert in a separate pass. Rate control and packing each run as one GPU dispatch instead of dozens, skip empty blocks, and no longer clear a 16 to 32 MiB table on every frame. The bitstream format does not change. On a Radeon 760M, mjc measured 4.51 ms to 3.24 ms per frame and about 61 MiB less video memory for 4K 4:2:0 HDR from the combined passes, and 7.99 ms to 5.60 ms for 4K 4:4:4 HDR from the rate control, packing and shader work after that. Measured here, a frame's GPU encode time went from 0.31 to 0.25 ms (4K 4:2:0) and from 0.64 to 0.39 ms (4K 4:4:4) on an AMD Radeon RX 9070 XT, from 0.32 to 0.21 ms and from 0.40 to 0.29 ms at 1080p on an NVIDIA RTX 3080, and from 4.5 to 3.9 ms and from 6.9 to 6.4 ms at 1080p on an Intel UHD 730. Cb and Cr of 4:4:4 streams keep their own wavelet passes: fusing them into the RGB pass was slower on all three GPUs. The PyroWave library also gains a faster decoder for client builds (on the UHD 730, a 1080p frame decodes in 2.0 instead of 3.3 ms for 4:2:0 and 2.5 instead of 5.4 ms for 4:4:4) and calls to reuse decode targets; the server does not use them. Contributed by [@mjc](https://github.com/mjc). Checked on the RX 9070 XT, the RTX 3080 and the UHD 730 with the PyroWave GPU and C API tests, decoding against v0.25.0-prerelease.1's library in both directions, benchmark cycles of every PyroWave mode and Pyrolight streams with its released decoder and with this one.
- **Streaming uses less CPU for encrypted video and PyroWave packets.** Video encryption uses AWS-LC and spreads large frames over the error correction threads. PyroWave frames for clients on the native protocol are copied from the encoder's buffer in one piece, so their blocks can arrive in a different order inside a frame. On an RX 9070 XT host, packetizing a frame takes 61 instead of 91 µs for a 4K PyroWave stream and 40 instead of 106 µs for an encrypted 1080p one; total server CPU over a stream did not change measurably. Contributed by [@mjc](https://github.com/mjc). Checked on the RX 9070 XT, an RTX 3080 and a UHD 730 with Pyrolight 6.2.15 and 6.3.0 streams of PyroWave (up to 4K and 4:4:4), H.264, HEVC and AV1, with and without video encryption.
- **More AMD games skip composition.** Compressed (DCC) game buffers and overlays that keep several memory planes in one buffer now go straight to the encoder. Contributed by [@mjc](https://github.com/mjc). Checked on an RX 9070 XT, an RTX 3080 and a UHD 730 with the hardware tests and benchmark cycles.
- **Game Mode composition, color conversion and Vulkan Video encoding ask the GPU for high priority**, so a game that keeps the GPU busy delays them less. Drivers that refuse it, for example because the service lacks `CAP_SYS_NICE`, keep the normal priority. Contributed by [@mjc](https://github.com/mjc). On an RX 9070 XT a server without `CAP_SYS_NICE` kept medium priority and streamed normally.
- **Pyroshine runs without anyone logged in, and no longer needs lingering.** The packaged service starts at boot (`multi-user.target`) with its own runtime folder, `/run/pyroshine-<user>`, instead of the user's `/run/user/<uid>`. `pyroshine pair`, `web` and `diag` and the tray reach it through a private D-Bus daemon in that folder, so they work over SSH and before login; the same interface is still offered on the desktop's session bus while one exists. Logging in or out of the desktop, or restarting its bus, no longer affects the server or a stream. Game Mode applications always get a private runtime and session bus, and never the desktop's: without a delegated user manager the sandbox starts its own `dbus-daemon`. Their environment is the service's, plus the user manager's when it runs, without the desktop's session variables; `PATH` adds the user's, `~/.local/bin`, `~/bin` and `/usr/games`. The service now also joins the `render` group, and packages depend on `dbus-daemon` (the health check warns when it is missing). `start-pyroshine.sh` remains as an alias. Upgrading needs no new step: the package moves an enabled service to the new boot target by itself (a disabled one stays disabled); restart it as after any upgrade. Lingering can be turned off. Contributed by [@ste94pz](https://github.com/ste94pz). Checked by the contributor on Ubuntu 26.04.1 with an RTX 3090 Ti and GNOME (package upgrade, start without login, CLI, Steam, Lutris/Proton, tray across login and logout, pairing notifications), and here with the test suites, hardware tests and Pyrolight streams on an RX 9070 XT and an RTX 3080, and with an upgrade of the Arch package.
- **Streaming uses less CPU and memory on the host.** Video is packetized and paced on its own threads instead of the shared async workers, and audio packets are sent straight from the encoder thread. Video error correction is computed in place, with AVX-512 and GFNI on CPUs that have them, and no longer builds a table of encoding matrices when a stream starts or changes. PyroWave packets are built straight from the encoder's output buffer, and a scaled PyroWave frame is submitted to the GPU once instead of twice. The startup health checks run in a short-lived child process, so the GPU drivers they load do not stay in the server's memory. GPU readings are taken every 5 seconds instead of every second while nobody has the web interface open; the stats in between repeat the last reading. H.264, HEVC and AV1 frames are converted straight into the encoder's input images on drivers that support it, which roughly halves the GPU conversion time at 4K. With Vulkan Video the encoder starts on the GPU as soon as the conversion finishes, without waiting for the CPU in between, and encoded frames reuse their buffers. The control connection waits for input, feedback and HDR changes instead of waking every 10 ms, PulseAudio clients are read straight into their buffers, and the color converter samples its GPU timing on one frame in 16. The audio encoder waits for frames without spinning, PyroWave encodes without per-pass GPU debug labels, and encoders on drivers with host query resets (such as RADV) reset their timing queries on the CPU instead of with a GPU dispatch. Release builds are optimized across all crates (full link-time optimization). Contributed by [@mjc](https://github.com/mjc). Checked on an AMD Radeon RX 9070 XT and an NVIDIA RTX 3080 with the hardware test suite, benchmark lifecycle cycles and Pyrolight streams of every codec, with and without encryption.
- **Scaled games can skip composition with H.264, HEVC and AV1.** When a game runs at another resolution than the stream, or scales its window with a viewport without cropping it, and nothing is drawn over it (no cursor, overlay or notification), its buffer goes straight to the encoder, whose converter letterboxes it the same way composition would. PyroWave, the Integer, Fill and Stretch scalers and the nearest-neighbour filter still compose. Contributed by [@mjc](https://github.com/mjc).
- **Box art supports PNG, JPEG, WebP, GIF, BMP, ICO, TIFF, PNM and QOI images.** Rarely used formats such as OpenEXR, Radiance HDR, TGA, DDS and Farbfeld are no longer decoded. Contributed by [@mjc](https://github.com/mjc).
- **PyroWave uses the protocol values upstream Moonlight reserved for it.** `/serverinfo` advertises PyroWave with upstream moonlight-common-c's `ServerCodecModeSupport` bits (`0x08000000` 4:2:0, `0x10000000` 4:4:4, `0x20000000` HDR10 4:2:0, `0x40000000` HDR10 4:4:4), and DESCRIBE asks clients for `bitStreamFormat` 100 (`x-ss-pyrowave.announceFormat`). Pyrolight 6.2.15 and earlier, Nightjar and Nonary-derived clients keep working: the legacy bits are still advertised, ANNOUNCE still accepts 16 and 3, and upstream's bits are sent only when older Pyrolight reads them correctly (every PyroWave profile available, or 4:2:0 alone); otherwise only the legacy bits are sent. See [PyroWave capability bits](PYROWAVE.md#capability-and-negotiation-extension).

### Fixed

- **A GPU that stopped responding is reported as such.** The reported cause was recognized by the wording of the driver's error, so a lost GPU with VA-API or NVENC, or a color conversion that never finished, was described as a repeatedly failing encoder.
- **A browser's microphone starts cleanly after another client's.** When a browser took over a session from a client at the same address, its first microphone packets could be dropped as late.
- **PyroWave converts colours between HDR and SDR more precisely.** When a stream converts a frame's colours (an HDR game on an SDR stream, or SDR or scRGB content on an HDR one), the encoder now reads the frame, the cursor and overlays at full precision and converts them in 32-bit floats. Before, half-precision rounding could shift saturated colours outside the stream's gamut by up to 4 of 255 steps of chroma; an RTX 3080 failed the PyroWave colour test for a PQ to SDR 4:4:4 picture. Encoding takes the same time on an RX 9070 XT, RTX 3080 and UHD 730. Checked with the PyroWave GPU tests on those three GPUs.
- **PyroWave no longer waits for the game's other frames on AMD hosts.** Game buffers stayed imported between frames, so an encode could wait for whatever the game was drawing next; mjc measured 11 to 14 ms per frame on a host that renders on a Radeon RX 5700 XT and encodes on a Radeon 760M. Each buffer is now imported for one encode only, which costs about 17 µs per frame on an RX 9070 XT. Contributed by [@mjc](https://github.com/mjc). Checked on the RX 9070 XT, an RTX 3080 and a UHD 730 with the PyroWave DMA-BUF import GPU test, PyroWave benchmark cycles (no descriptors left open) and Pyrolight streams.
- **Game Mode applications see a Wayland session.** They get `XDG_SESSION_TYPE=wayland`, so input remappers such as AntiMicroX pick their Wayland backend, and toolkits that follow it (Qt 6, recent Electron) run natively instead of through XWayland. The tray no longer shows "not running" while it connects, and reconnects after losing the server. Contributed by [@ste94pz](https://github.com/ste94pz).
- **Desktop Mode recovery no longer blocks Game Mode.** When the desktop's displays could not be restored after a Desktop Mode stream, Game Mode can start again once the stream is torn down; only Desktop Mode waits for Restore Desktop. A recovery record is dropped only when logind confirms its login ended, even if the next compositor reuses the Wayland socket, and only after the streaming audio sink is removed (also found by its module when PipeWire does not report the owner). Before a takeover is committed, restore closes the virtual capture first and does not reapply an unchanged layout, and capture links to the PipeWire node by its serial. Contributed by [@ste94pz](https://github.com/ste94pz). Checked by the contributor with GNOME on Ubuntu (capture setup, recovery after a compositor crash, audio cleanup, Game Mode afterwards).
- **Memory no longer grows steadily during long XWayland game sessions.** The same window cleanup callback was registered again on every frame. Contributed by [@mjc](https://github.com/mjc).
- **Moonlight can resume a session after the video encoder was idle for more than 60 seconds.** The rebuilt encoder now waits for the client to reconnect before it shuts down again, so the client no longer reports "No video received from host." Contributed by [@mjc](https://github.com/mjc).
- **HDR games show cursors and Steam notifications with the right colors.** When a Wine game declares HDR on a child surface, or the cursor uses another color space, they are now drawn in HDR. With H.264, HEVC and AV1 the encoder's color converter draws them over the game itself, so an HDR game with a visible cursor still goes straight to the encoder; PyroWave composes such frames. Scaled Steam notifications keep their size and position, and HDR detection follows the actual size and position of scaled windows. Switching between HDR and SDR redraws the whole picture, so unchanged areas keep the right colors. Contributed by [@mjc](https://github.com/mjc).
- **H.264, HEVC and AV1 streams no longer lose packets in bursts on fast links.** Frames that need several sends were sent at once at the network card's full speed, which overflowed the socket buffer and dropped runs of packets on large frames and keyframes, and automatic error correction then rose sharply. They are now paced at four times the stream bitrate, at least 100 Mb/s so keyframes of low-bitrate streams still leave within about one or two frames, and at most 80% of the host's Ethernet link speed when it is known; small frames still go out at once. Contributed by [@mjc](https://github.com/mjc).
- **A reconnect or codec change no longer raises error correction from the previous stream's losses.** Loss reports left over from before the change are discarded. Contributed by [@mjc](https://github.com/mjc).
- **Reconfiguring a stream on NVIDIA no longer leaves GPU file descriptors open.** Every change that rebuilt the H.264, HEVC or AV1 encoder (resolution, frame rate, bitrate, encryption or HDR) kept two `/dev/nvidia0` descriptors until the session ended, so a session reconfigured many times could run out of descriptors. Checked on an NVIDIA RTX 3080 and an AMD Radeon RX 9070 XT with benchmark reconnect cycles.
- **Long video sessions keep streaming when the packet counter wraps** in builds with integer overflow checks enabled. Contributed by [@mjc](https://github.com/mjc).

## [v0.24.2] - 2026-12-13

### Added

- **Sunshine-compatible launch environment.** Applications and their host commands get the twelve `SUNSHINE_*` launch variables and matching `MOONSHINE_*` names: the catalog identity, the requested size, FPS, HDR, audio layout and VRR, the name you gave the paired client, the gamepad mask, the host-audio and game-optimization requests (recorded only, not implemented) and a random UUID for each launch. The values are fixed when the application starts, so a reconnect does not change them; HDR is what the client asked for, not what was negotiated. Like Sunshine, an unreadable value falls back to its default instead of refusing the launch, and `surroundParams` is passed on only in its digit form. See [Configuration](CONFIGURATION.md). Contributed by [@ste94pz](https://github.com/ste94pz) in [#32](https://github.com/karsyboy/pyroshine/pull/32).

- **Paired Do/Undo preparation commands.** Applications, every scanner and per-application overrides accept `prep_command = [{ do = [...], undo = [...] }]`. Do commands run in order after the pre commands; when the application stops, or the launch fails or is cancelled, only the completed ones are undone, in reverse order, before the post commands. The Web UI can add, edit and reorder the pairs. Contributed by [@ste94pz](https://github.com/ste94pz) in [#32](https://github.com/karsyboy/pyroshine/pull/32).

- **Per-application overrides for discovered games.** `[[application_override]]`, keyed by catalog key (such as `lutris:petit-planet`), changes the title, command, hooks, environment, profile, frame limit and other settings of one Steam, Lutris, Heroic, Epic, Bottles, Faugus or desktop entry. Unset fields follow the scanner; optional ones can be cleared; hook lists can be appended to or replaced. IDs, visibility and the scanner cache are not changed, and an override is kept while its game is missing. Edit or reset them with **Edit** on the Applications page; changes apply after a restart. Contributed by [@ste94pz](https://github.com/ste94pz) in [#32](https://github.com/karsyboy/pyroshine/pull/32).

### Changed

- **Post commands are now awaited.** The session waits for Undo and post commands before it accepts another launch or finishes stopping the service, so they can no longer race the next session. Each still has 90 s, within a shared 180 s cleanup budget, and each hook runs in its own process group, which is killed with everything the hook started when it is cancelled, times out or fails. A hook that exits non-zero is logged as a warning, as before; only a hook that cannot be confirmed stopped makes Pyroshine restart. The packaged and Nix services now use `KillMode=mixed` and `TimeoutStopSec=270`, so stopping or restarting the service can take up to 4.5 minutes while a hook is still running; custom units need the same settings. In-place restart from the Web UI is refused after an incomplete teardown. Contributed by [@ste94pz](https://github.com/ste94pz) in [#32](https://github.com/karsyboy/pyroshine/pull/32). Checked with the workspace tests and end-to-end Pyrolight streams on an AMD host with pre, Do/Undo and post commands (including failing ones), a desktop-scanner override and the launch variables. Not checked: real Moonlight or Nightjar clients and networks, NVIDIA hosts, HDR, the Web UI override dialog, Steam and Lutris scanners with real launchers, a hook that cannot be stopped, and the GPU, controller and reconnect hardware suites.

## [v0.24.1] - 2026-12-13

### Fixed

- **Steam's on-screen keyboard no longer reopens after every submit in X11 games.** Path of Exile 2 and other games that ask for Steam's keyboard whenever they become active with a text field selected were deactivated each time the keyboard opened, so they asked again as soon as it closed, and the keyboard could not be dismissed without restarting the game. The game now stays the active window (`_NET_ACTIVE_WINDOW`) while Steam's keyboard or overlay holds the keyboard over it, as it does under gamescope's SteamOS session. Native Wayland games are not affected by this change; Path of Exile 2 under `PROTON_ENABLE_WAYLAND=1` behaves correctly when Steam Input is enabled for it. Also enable Steam Input if pressing **Submit** with A opens the keyboard once more: without it, the game reads the controller directly and sees the same A press. Checked with Path of Exile 2 on Proton-CachyOS 11 on an AMD host in a real Game Mode stream, with and without Steam Input. Not checked: other games, NVIDIA hosts, and the GPU, controller and reconnect hardware suites.

## [v0.24.0] - 2026-12-12

### Added

- **Encryption policies for LAN and WAN clients, and encrypted RTSP setup.** The new `[stream] lan_encryption_mode` and `wan_encryption_mode` options work as in Sunshine: `0` never encrypts video, `1` encrypts it when the client asks, and `2` requires encrypted setup, audio and video and refuses clients that cannot do it. Clients that support it, such as Pyrolight and current Moonlight, now always encrypt the RTSP setup, with a new single-use key for every connection and resume. Older clients keep plaintext setup where the policy allows it. Whether a client counts as LAN or WAN is decided from its actual address on every launch and resume. Unlike Sunshine, a global IPv6 client on one of the host's own network prefixes counts as LAN. Bandwidth calibration follows the same per-client policy. See [Configuration](CONFIGURATION.md#stream) and [Security](SECURITY_ADMINISTRATION.md#stream-encryption). Contributed by [@ste94pz](https://github.com/ste94pz) in [#30](https://github.com/karsyboy/pyroshine/pull/30). Checked with Pyrolight 6.2.14 on an isolated test network against an RX 9070 XT: LAN, WAN, same-network IPv6 and routed IPv6 clients, PyroWave and HEVC, launch and resume, and refusal of unencrypted clients and reused keys under `2`. Not checked: Nightjar, PyroDeck, Moonlight for iOS and Android, real Wi-Fi and internet paths, HDR and the microphone.

### Changed

- **Video to WAN clients is encrypted by default** when the client supports it (`wan_encryption_mode` defaults to `1`), even if the configuration has `video.encrypt = false`. LAN clients stay unencrypted unless `video.encrypt = true` or `lan_encryption_mode` is set. To keep video unencrypted everywhere, set both modes to `0`.

### Fixed

- **A clean service stop no longer shows as a failure.** After SIGTERM or Ctrl+C, for example from `systemctl stop` or a restart, Pyroshine exits with status 0 once the session has been cleaned up, so systemd no longer marks `pyroshine@.service` as failed. A cleanup that fails or does not finish still exits with an error. Contributed by [@ste94pz](https://github.com/ste94pz) in [#31](https://github.com/karsyboy/pyroshine/pull/31). Checked by stopping the server while idle and during a live session.

## [v0.23.1] - 2026-12-11

### Added

- **Keyboard and mouse remappers work in Game Mode.** Keyboards and mice that an application creates through the sandbox's uinput proxy now reach the game: key and button presses, pointer motion (relative and absolute) and scrolling. An example is AntiMicroX turning controller buttons into keys and mouse movement. Before, the devices were created but nothing read them. Controllers created this way, Desktop Mode and the client's own input are unchanged. A key that both the client and such a device hold stays down until both release it, and a device that goes away, including a remapper that is killed, releases what it held. Text typed from Moonlight or Steam's on-screen keyboard no longer releases a modifier the client is holding. Contributed by [@ste94pz](https://github.com/ste94pz) in [#29](https://github.com/karsyboy/pyroshine/pull/29). Checked by the contributor with AntiMicroX and Moonlight for iOS on an NVIDIA host, and on an AMD host with a virtual keyboard and mouse in a real Game Mode stream and with a compositor test.

## [v0.23.0] - 2026-12-10

### Added

- **Motion controls for a pad of unknown type, and more virtual pads.** The new `[stream.control.gamepad] motion_profile` option picks the virtual pad for a pad whose type the client does not know but which has a gyroscope: `dualsense` (the default), `dualshock4`, `switch_pro`, `steam_controller` or `off` (an Xbox pad without motion). DualShock 4 pads are new, and Switch Pro pads now have motion sensors. A client with two touchpads, such as a Steam Deck with Moonlight 6.2 or later, gives a Steam Controller its left and right trackpads and a PlayStation pad the two halves of its touchpad. See [Configuration](CONFIGURATION.md). Ported from Moonshine f803a21.
- **A Steam pad without a model becomes a Steam Controller (2026).** A pad that the client reports as a Steam pad but without Pyrolight's classic or Deck model, as upstream Moonlight 6.2 sends for a Steam Deck, now shows as the 2026 Steam Controller with its gyro, back buttons and trackpads, instead of an Xbox pad. Steam and SDL see it; it has no kernel driver, so programs that read evdev do not. Pyrolight's classic Steam Controller and Steam Deck models are unchanged. Ported from Moonshine f803a21.
- **Xbox pads forward trigger rumble** to the client. Ported from Moonshine f803a21.

### Changed

- **Virtual controllers are created with Pyroshine's own uhid code, without Inputtino.** Every model is now a uhid device that the kernel's own driver binds: Xbox pads are Xbox Wireless (Bluetooth) controllers `045e:0b20`, DualSense and DualSense Edge stay `054c:0ce6`/`054c:0df2`, Switch Pro is `057e:2009`, and the classic Steam Controller and Steam Deck keep Pyroshine's native Valve reports (`28de:1102`/`28de:1205`), now on the same code as the other pads. Both Xbox Elite generations now show as an **Elite Series 2 over Bluetooth** (`045e:0b22`) with their four paddles, which SDL reads from that controller's report; they were a Series 1 or wired Series 2 `xpad` device. Feedback still follows the stream's current owner and never blocks input. A pad of unknown type that has a gyroscope now shows as a DualSense by default; set `motion_profile = "off"` to keep the Xbox pad. Ported from Moonshine f803a21 and extended to the fork's DualSense Edge, Elite and Valve models. Checked with the report tests and with real uhid devices on Linux 7.3, where every model's kernel driver bound and every pad was removed cleanly; streaming with a real Pyrolight client, Steam's recognition of each model and the Elite's paddles in SDL have not been tried yet.

### Removed

- **Inputtino, libevdev and libc++.** The vendored Inputtino tree, its patch series, `scripts/vendor-inputtino.sh` and its sanitizer checks are gone, and packages no longer depend on libevdev. Pyroshine's virtual pads need `/dev/uhid`; `/dev/uinput` stays for the sandbox's uinput proxy. Ported from Moonshine f803a21.

### Fixed

- **DualSense accelerometer units.** The virtual DualSense reported acceleration in the wrong scale. Ported from Moonshine f803a21.
- **Light touches on a controller touchpad are no longer lost.** Touchpads now follow the client's touch-down and touch-up events. Ported from Moonshine f803a21.

## [v0.22.1] - 2026-12-07

### Security

- **The `rsa` crate removed.** `rsa` 0.9 carries the Marvin timing advisory (GHSA-c38w-74pg-36hr), which lets an attacker who can time many RSA decryptions recover the key. Pyroshine never decrypted with it: it only generated the server's 2048-bit TLS key on first start. That key, the certificate's random serial number and the RSA-4096 pairing test's key now come from aws-lc-rs, the library that already handles Pyroshine's TLS, so `rsa` is no longer built. Existing keys and certificates are kept as they are. Covered by the TLS identity and pairing tests, including an RSA-4096 client; a first start with a real client has not been tried yet.

## [v0.22.0] - 2026-12-07

### Added

- **Play: settings for one application, and recently played first.** Right-click a poster (long-press on a touch screen, or the context menu key) to give that application its own stream settings; its poster shows a badge and the stage says which settings the next stream uses. **Stream settings** switches between the defaults and the selected application, and **Use the defaults again** removes them. The posters are ordered with the running application first, then the ones this browser played most recently, then the rest by name. The arrow keys, Home, End and Enter work anywhere on the page when no control has focus. Ported from Moonshine 2c55cb0's play page into Pyroshine's own Play page; the settings stay in this browser. See [Play in the browser](MANAGEMENT.md#play-in-the-browser). Checked in a test browser with a mouse and keyboard; the long press on a phone or tablet has not been tried yet.

### Changed

- **Browser streams use BBR congestion control.** The web player's WebTransport connection used Cubic, which upstream Moonshine found could not hold 50 Mb/s over a 50 ms round trip (up to 2 s of delay without loss, lost frames at 0.1% loss) and failed at 20 Mb/s when packets arrived out of order. BBR keeps the link's delay in those cases. Quinn marks its BBR as experimental. Ported from Moonshine d53a7c5. Checked with a browser stream on this computer only; a slow or lossy network has not been tried yet.

### Fixed

- **NixOS: `/dev/uinput` for headless gamepads.** The Nix module now enables `hardware.uinput`, whose udev rule gives `/dev/uinput` to the `uinput` group after the package's rule runs. Headless users add both `uinput` and `input` to their groups; see [NixOS](NIXOS.md#headless-input-and-sleep). Ported from Moonshine e8cc3df (moonshine#297); not yet tried on a NixOS machine.
- Desktop Mode no longer stays blocked with "Recovery belongs to a different
  graphical login" after a reboot or a new login. A recovery journal from a login
  that has ended is now archived instead of blocking every later launch. Covered
  by the Desktop Mode tests; a real reboot has not been tried with this build yet.
- **Builds no longer fetch the tray library from Git.** The tray now uses
  `ksni` 0.3.8 from crates.io instead of a Git revision, whose submodule
  download from git.launchpad.net was refused and stopped the release build. The
  focus token Plasma sends with a tray click still reaches the browser window;
  checked on a private D-Bus session bus, not yet clicked in a Plasma panel.

## [v0.21.2] - 2026-12-03

### Changed

- **"This screen" in the web player streams at the size it is shown at.** It used to stream at the display's size even in a window, so the browser shrank the picture to fit. Now a stream that starts in a window streams at the window's size, and one that starts in full screen (the **Full screen** setting) at the display's. The stream bar's **Full screen** button (or Ctrl+Alt+Shift+X, or Escape to leave) switches, and the stream follows: it reconnects at the new size, which takes a moment, and the host's display changes with it. Audio, input and the microphone carry on. Fixed resolutions are unchanged. Checked in a test browser by resizing its window; switching real full screen in Chrome or Edge has not been tried yet.

## [v0.21.1] - 2026-12-03

### Security

- **rustls 0.23.47.** The TLS library used by pairing, the HTTPS API and the web interface moves from 0.23.45 to 0.23.47, which fixes four advisories: a session's debug output could include TLS secrets (GHSA-c8m5-c952-6cm4), a compressed certificate could make a client allocate up to 1 GiB before authentication (GHSA-h2v8-394m-p7vv), a forged ServerHello could make later connections skip post-quantum key exchange (GHSA-w44r-93j7-qv28), and a rejected encrypted ClientHello could leak buffered data (GHSA-vp88-798v-h67f).
- **mio 0.7 removed.** The audio packet clocks used the unmaintained `mio-timerfd` crate, the only user of mio 0.7, which carries a named-pipe advisory (GHSA-r8w9-5wcg-vfj7). That bug is Windows-only and never affected Pyroshine, but the clocks now use a small timerfd wrapper of their own, so mio 0.7 is no longer built. The wrapper keeps the same timer behavior; it is covered by unit tests and the workspace suite but has not yet been checked in a live stream with a real client.

## [v0.21.0] - 2026-12-02

### Changed

- **Automatic FEC raises protection as soon as a block is lost, so a stream can start without parity.** With `fec_mode = "auto"`, a block the client could not recover used to raise parity by 5 points only at the end of a one-second window, so a stream that started at 0% lost frames for several seconds before it was protected. Now the client's report raises parity before the next frame, to the share of the block that was lost plus half again. Protection then holds for 5 seconds after loss (10 for H.264, HEVC and AV1) instead of starting to fall at once. On a clean PyroWave link it falls by a quarter each second instead of one point every two seconds, so 20% reaches 0% in about ten seconds instead of forty. `fec_percentage = 0` is now a practical starting point for PyroWave: on a 1 Gb/s stream, 20% parity added about 1 ms to every frame's send. Checked with the controller's unit tests; not yet tested against a real lossy link.
- **Automatic FEC no longer pushes the stream above its bitrate.** Parity used to ride on top of the bitrate the client asked for, so a 700 Mb/s PyroWave stream sent about 870 Mb/s while FEC was at 20 %, adding load to a link that might already be losing packets. With `fec_mode = "auto"`, every encoder (PyroWave, and H.264, HEVC and AV1 on Vulkan Video, VA-API and NVENC) now makes room for the parity instead: video plus parity stay at the bitrate. The encoder's share drops as soon as parity rises, holds for 10 seconds, then recovers gradually, so the picture stays steady through a lossy stretch; the conventional encoders change their target without a keyframe. On a clean link parity stays at 0 % and the encoder keeps the full bitrate, so wired streams are unchanged. Fixed FEC still adds parity on top.
- **Pixelforge v0.15.0.** Pyroshine's Vulkan Video encoder library is updated to Pixelforge v0.15.0 (from upstream Moonshine, by Hans Gaiser), which reads each encoded frame back from cached memory and locks every GPU queue for device-wide waits. Pyroshine now holds those locks when it waits for the GPU after a failed colour conversion, so the wait no longer races the encoder's readback thread. Pyroshine's own Pixelforge changes are carried forward.

### Added

- **PyroWave in the browser.** Play's **Stream settings** offer PyroWave where the browser has WebGPU and the host encodes PyroWave, with an optional **Full chroma (4:4:4)** switch, in SDR and HDR. The host sends Pyroshine's own PyroWave frames over the browser stream, and the page decodes them with WebGPU. Automatic never chooses PyroWave, since it takes several times the bitrate; choosing it raises a lower bitrate to about 1 bit per pixel (1.5 with 4:4:4), and the host refuses a bitrate whose frames would not fit PyroWave's 1 KiB to 3 MiB (from upstream Moonshine, by Hans Gaiser).
- **Epic Games Launcher games.** A new `epic` application scanner offers the games installed by the Linux Epic Games Launcher, with their catalog titles and the box art the launcher has cached, and starts each through the launcher's deep link, so the launcher keeps handling sign-in, updates and cloud saves. Unfinished installs, add-ons and Fab content are left out, and a desktop shortcut to an Epic deep link counts as the same game (from upstream Moonshine, by Antonio Mancini and Hans Gaiser).
- **Session history keeps the stream's graphs.** Opening a session in **Logs → Session history** shows the graphs Home shows while streaming, over the whole session: frame latency by stage, bitrate, frame rate, FEC and GPU load. Sessions up to about six minutes keep one point per second; longer ones average neighbouring seconds but keep the slowest frame and every loss report, so a session's graphs stay under about 300 KB. Gaps mark times without a client. A running session is saved every two minutes, so one cut short by a Pyroshine restart keeps most of its graphs. Sessions recorded before this version have no graphs.
- **FEC and client loss on Home and in the history.** A new graph shows the parity the frames carried each second and marks the seconds in which the client reported blocks that were repaired or lost. Home's video card shows the FEC policy and, for PyroWave, how frames are paced with the known link speeds. The client's loss reports are counted as they arrive on the control stream, not only the ones the encoder sees.
- **Network troubleshooting on Home and in the history.** A Network graph shows the round-trip time to the client, the time spent waiting for the video socket, packets the host's own network queue dropped, and the keyframes and reference invalidations the client asked for after losing frames. The FEC graph also marks the largest share of a block the client lost, which shows whether loss came in bursts too large for the parity. Each session's summary records the worst burst against the block size and parity, how long FEC sat at its maximum, round-trip time, host queue drops, socket waits, the client's recovery requests and audio underruns. **Diagnosis** names video the client lost, with whether the host's queue dropped it, and drops at the host's queue. All of it is counted where it already happens, never per packet.
- **More to troubleshoot with in each session.** A session now records the packet size, encryption, FEC policy, PyroWave pacing and link speeds, the Pyroshine version, a stream mode that changed when the client resumed, and a summary of FEC (average, highest, how long it was on), missing packets with repaired and lost blocks, keyframes, the game's own frame rate and how many frames were composited.

### Fixed

- **A game at another resolution than the stream is shown like on a monitor, not zoomed and cut off.** In Game Mode a game window smaller than the stream used to be scaled up to fill it, and so was any small window the game focused: a 74x36 popup zoomed the whole picture, game included, about 50 times, hiding the menus needed to change the resolution back. Windows were also drawn at the corner of the screen while clicks went to where the game had placed them, and a windowed game that resized itself was moved to the corner. Now a game window is drawn 1:1 where it placed itself (Wine centers a windowed game), with black around it instead of Steam's Big Picture, which no longer takes clicks there. A game larger than the stream is scaled down to fit, and a fullscreen game set to a lower resolution keeps Proton's letterboxing. A scaling mode chosen in Steam (Fit, Fill, Stretch, Integer) still scales up.

## [v0.20.0] - 2026-12-01

### Changed

- **Feature parity with upstream Moonshine v0.20.** This release brings in Moonshine's v0.19 and v0.20 features: the application sandbox and profiles, streaming in the browser, `-steamos3` and "Switch to Desktop", the gamescope wrapper, the per-distribution install script, starting without the session bus, and Pixelforge v0.14.1. Moonshine's reference-frame recovery, bitrate overhead fit, keyboard layout, pairing and healthcheck fixes were already in Pyroshine 0.18.8. Left out on purpose: the ferriscope compositor and its WSI layer (Pyroshine keeps its own compositor and never intercepts Vulkan), Moonshine's control panel (Pyroshine's web interface, tray and `pyroshine pair` cover it), the `stream.video.rate_control` option, the per-frame statistics socket and the getting-started guide (Home and the six pages explain themselves).
- **Every Game Mode application runs in a sandbox** (from upstream Moonshine, by Hans Gaiser). Applications start under bubblewrap in a PID namespace of their own, so stopping a session stops every process the game started, also ones that went to the background. The sandbox shows the game only the stream's gamepads, and a udev rule keeps those pads away from the desktop's user. Each sandbox gets a systemd user manager and session bus of its own, so `systemctl --user` works in the stream, and a uinput proxy lets Steam Input create its controllers. It is not a security boundary. The sandbox replaces the `moonshine-session.service` user unit. Pre and post commands now run on the host, outside the sandbox. The application's journal lines carry its title, so read them with `journalctl -t '<title>'`. Exit reports, the check for a running desktop Steam, frame limits and the user manager's environment work as before. Desktop Mode is unchanged and its gamepads still go to the desktop. **bubblewrap is now required**; on Ubuntu the `.deb` installs an AppArmor profile so the sandbox may use user namespaces. The packaged service now delegates its cgroup and drops its `DeviceAllow` list. Checked with the sandbox tests on an AMD host; Steam Input, the Deck and DualSense pads in the sandbox, and NVIDIA have not been tested yet.
- **A new look for the web interface, closer to upstream Moonshine's.** A pixel-art night banner with a campfire that burns higher while a client streams, the Pixelify Sans display face, an ember accent, stepped pixel corners on buttons, pills and the page list, and light, dark or automatic appearance. Six pages instead of nine: **Home**, **Play**, **Clients**, **Applications**, **Settings** (with the **Updates** and **Maintenance** tabs) and **Logs** (with **Diagnostics** and **Session history**); old links still open the right page. Home also shows the host's health and what the server offers while nothing streams. Buttons lost MUI's ripples and grey highlight boxes; keyboard focus shows as a ring inside the button.
- **Play works like a console's menu.** The selected application fills a stage with its box art and a large **Play** button; the posters below are chosen with the mouse, the arrow keys or a gamepad (A plays, Y or Start opens the stream settings), and the stream settings moved to a side panel.
- **Desktop Mode's Authorize remote input and Restore desktop buttons moved to Settings → Desktop Mode.** Home shows a notice linking there only while Desktop Mode waits for a reconnect or couldn't restore the displays.
- **Shorter, plainer wording across the web interface** and in the settings descriptions.
- **Home's stream graphs follow upstream Moonshine v0.20's.** The small trend lines under each reading became four larger graphs over the last two minutes: frame latency stacked by pipeline stage with the slowest frame of each second, the bitrate on the wire against its target with keyframes marked, frames sent and the game's frame rate against the target, and GPU and encoder load. Point at or touch a graph to read a moment (the latency graph lists every stage), and turn off **Follow** to hold it. Home keeps the last stream's graphs after it ends. The stream card is tidier too: one row of mode, video, bitrates, audio and duration, and **Play in this browser** beside **Pair a client** while nothing streams.

### Added

- **Play in the browser** (from upstream Moonshine v0.20, by Hans Gaiser). The web interface's new **Play** page streams an application to the browser over WebTransport, with keyboard, mouse, touch, gamepads, an on-screen controller and the microphone, in Chrome, Edge and Firefox. The browser is a client like Moonlight: a Moonlight or Pyrolight client that resumes the session takes it over, and **Resume here** continues a session whose client left. It uses the web interface's port over UDP (47990), only from the interface's own page with a single-use token of a signed-in administrator; `[management] browser_streaming = false` turns it off. Pyroshine sends the browser the encoder's frames directly and keeps its own session ownership, so reconnects and takeovers follow the same rules as for Moonlight. Checked with Chromium on an AMD RX 9070 XT (HEVC at 1440p, 60 and 120 FPS, H.264 at 1440p60, disconnect, resume at another frame rate, stop, and `pyroshine-gamescope`); Firefox, Edge, the microphone, gamepads and a Moonlight takeover have not been tested yet. AV1 is not offered: Chromium refuses its key frames from Pixelforge, which Moonlight clients and dav1d decode.
- **Profiles.** An application or scanner with `profile = "<name>"` runs with a home folder of its own and a private `/tmp`, for example to stream a second Steam account while the desktop's Steam keeps running. Scanners read the launcher's data in the profile (from upstream Moonshine).
- **`host_gamepads`** gives an application the computer's own controllers besides the stream's, and **`[sandbox] devices`** adds device nodes to the sandbox (from upstream Moonshine).
- **Steam's "Switch to Desktop" ends the session.** The default Steam commands now use `-steamos3`, and the sandbox gives Steam a `steamos-session-select` that closes it (from upstream Moonshine, by Martha Augsburger).
- `moonshine-bench --profile` and `--test-pads`, and a `moonshine-sandbox-test` tool that runs a command in the sandbox without a GPU.
- **The install script picks the installation method** (from upstream Moonshine, by Hans Gaiser): the signed `[pyrowave]` pacman repository on Arch and its derivatives, the `.deb` on Debian and Ubuntu, the `.rpm` on Fedora, a layered `.rpm` on Fedora Atomic, and `/opt` on SteamOS and other distributions. It checks every download against `SHA256SUMS`, keeps the method of an existing installation, and offers `--method`, `--dry-run` and `--input-group`. Run it again to upgrade, or with `--uninstall`.
- **`pyroshine-gamescope`** runs a game in Gamescope at the client's resolution and frame rate, for example as the Steam launch option `pyroshine-gamescope -- %command%`; outside a stream it runs the game as it is. Packages also install it as `moonshine-gamescope` (from upstream Moonshine, by BigDiaB).

### Fixed

- **`pyroshine-gamescope` and other nested Xwayland servers start in the sandbox** (from upstream Moonshine, by Hans Gaiser). The sandbox shared the host's `/tmp/.X11-unix`, which belongs to root and so to `nobody` in the sandbox's user namespace, and Gamescope's Xwayland refuses such a folder. The sandbox now has its own `/tmp/.X11-unix` with the host's X11 sockets bound in, and the host's X11 lock files are mounted read-only, so an Xwayland in the sandbox, which cannot see the host's processes, no longer deletes them as stale. Checked with `gamescope -- vkcube` in a sandboxed bench session on an AMD host.
- **High PyroWave bitrates no longer drop frames on the host's own network queue.** A late frame could be sent at up to four times its bitrate, and a bitrate above what the host's link carries always overflowed it; the excess queued in front of the network card, where the default `fq_codel` dropped whole 64 KiB send batches after Pyroshine had sent them. The client then missed dozens of packets in a row per FEC block, so 1–1.5 Gb/s PyroWave on 2.5 GbE lost about one frame in eight however clean the wire was. The sender never paces faster than 93% of the host's Ethernet link, a PyroWave bitrate above what the link carries is lowered to the most it can (about 1.97 Gb/s on 2.5 GbE at no parity, leaving each frame a tenth of its interval to absorb a late encode; logged), and automatic FEC only uses the headroom left beside the video. A GSO send now carries at most 16 packets instead of up to 47, so one dropped send fits within the FEC parity. Pyroshine warns when the host's network queue drops packets during a stream; it reads the queue's own drop counter, since `fq_codel` drops reach no socket counter, and the [tips](TIPS.md#stop-high-pyrowave-bitrates-from-losing-frames-on-the-host) show how to switch the interface to `fq`, which stopped the loss in a short real-link test on 2.5 GbE. Wi-Fi, bridged and VPN routes are not bounded. Unit-tested; not yet checked on a real 2.5 GbE stream.
- **High PyroWave bitrates no longer lose packets to the host's own per-flow queue limit.** The video socket asked for a 2 MiB send buffer (4 MiB once Linux doubles it), which let one frame queue about 13 ms of data at 2.5 GbE below Pyroshine, more than `fq` keeps per flow (100 sends) and more than `fq_codel` lets wait (5 ms). The queue then dropped packets after Pyroshine had sent them, so neither the sender nor its pacing saw the loss. The socket now keeps the system's default buffer (`net.core.wmem_default`, about 208 KiB on most hosts), so the kernel holds back the sender before the queue overflows, and the rest of the frame waits in Pyroshine's pacer instead. No setting changes. A two-minute 1.5 Gb/s PyroWave stream on a 2.5 GbE host with `fq` ran at 120 FPS and the full bitrate with no queue drops and no NIC transmit errors; `fq_codel` hosts and 10 GbE links have not been tested.
- **Automatic FEC now lowers its parity on a clean link.** Moonlight clients report only frames that lost packets, and a feedback window ended only after 120 reports, so on a clean link `fec_mode = "auto"` kept its starting `fec_percentage` (20% by default) for the whole stream. A window now also ends after one second, a second without reports counts as clean, and PyroWave parity falls to `fec_min_percentage` within about 40 seconds of loss-free streaming (conventional codecs more slowly). A resumed client starts again from `fec_percentage`.
- **PyroWave frames reach wired clients sooner.** A frame decodes only once all of it arrived, and every frame was spread across the time its size represents at the stream bitrate, which below the link's capacity cost most of a frame interval (about 5–6 ms at 500 Mb/s and 120 FPS on 2.5 GbE). Pyrolight now reports its wired Ethernet speed when the host offers to take it (`x-ss-pyrowave.linkMbps`), and when both ends are wired, frames are sent at 80% of the slower link (about 1.4 ms in that example), never slower than before. Wi-Fi, VPN and other clients keep the bitrate pacing. The client's link also bounds the bitrate and its automatic FEC, so a 1 GbE client behind a 2.5 GbE host no longer gets more than its port carries. The new `[stream.video] pyrowave_pacing` setting (`auto`, `bitrate` or `link`, also in the web interface) forces either pacing. Needs Pyrolight with the matching change; unit-tested, not yet measured on a real stream.
- **QoS marking also covers IPv6 and the host's own queue.** Streams to IPv6 clients (with `address = "::"`) are now marked like IPv4 ones (video CS5, audio CS7), and audio packets get the interactive socket priority, so a priority-banded qdisc (`pfifo_fast`, `fq`) sends them ahead of a video frame's chunks. Bandwidth calibration marks IPv6 runs too.
- **`pyroshine` on a portable install's `PATH` now finds its PyroWave library.** Run from a shell, `/opt/pyroshine/bin/pyroshine` found the bundled library only through `start-pyroshine.sh`, so `pyroshine healthcheck` and `pyroshine diag` reported PyroWave as unavailable while the service streamed it. Pyroshine now loads the library installed beside its executable (`<prefix>/lib`) before the loader's search; `MOONSHINE_PYROWAVE_LIBRARY` still overrides it.
- **The install script's Fedora Atomic instructions put the health check first.** After the reboot, it told you to start the service and then run `pyroshine healthcheck`, which then reported the service's own ports as in use.
- **A fullscreen game set above the stream's resolution is shown whole.** A game still set to a resolution saved from another client or monitor showed only its top-left part, often hiding the settings needed to change it. It now keeps its resolution and is scaled down into the stream, and the mouse reaches all of it; setting the stream's resolution or lower returns to the usual 1:1 output. A maximized window, whose frame overhangs the screen by a few pixels (World of Warcraft with `GxMaximize`), stays at the stream's size and is still exported directly.
- **The Applications list no longer keeps a row from another launcher when the source filter changes.** A game installed in two Steam library folders is listed twice under one key (the second as a duplicate), and the page reused one of those rows for whatever came first under the new filter.
- **`SHA256SUMS` lists the release's file names.** It listed `./dist/pyroshine-install.sh` and `./`-prefixed names, so `sha256sum -c` in a download folder could not find the install script.
- **Pyroshine starts without waiting for the session bus.** It used to wait for the user's D-Bus session before its health check, retrying every 20 s, so a user manager that started late held up streaming. The management interface and the tray now connect in the background and retry; streaming works meanwhile (from upstream Moonshine, by Hans Gaiser).
- **NixOS: the module and the packages share one set of rules.** The NixOS service now runs in the `pyroshine` group like the packaged service, installs the packages' udev and polkit rules, and enables polkit, so sleep inhibition works and the health check no longer warns that the stream's gamepads belong to a group the server is not in. A `moonshine` group in `extraGroups` from older instructions is harmless (polkit part from upstream Moonshine).
- **H.264 and HEVC streams stay within their level.** Pixelforge v0.14.1 sizes the reference picture buffer from the stream's level instead of only from what the GPU allows, so a large reference window no longer raises a stream past level 5.2, which many decoders stop at, and the bitstream buffer is aligned to the device (from upstream Moonshine and Pixelforge, by Hans Gaiser). Pyroshine's own Pixelforge changes are carried forward.

## [v0.18.9] - 2026-11-24

### Fixed

- **Wine and Proton games on Wayland are exported without composition.** Wine's Wayland driver presents a game on a subsurface above a transparent placeholder window, which Pyroshine always composited (reported as `transparent` or `subsurfaces`), including HDR games such as World of Warcraft under GE-Proton with `PROTON_ENABLE_WAYLAND=1 PROTON_ENABLE_HDR=1`. A subsurface that fills the stream and is opaque is now exported directly with its own HDR description. When a game window is scaled to the stream, the sizes behind it are logged once per change. Hardware-tested on an AMD RX 9070 XT, with the compositor GPU tests and a real HDR stream; not yet tested on NVIDIA or Intel.
- **Windowed Wine apps no longer flood the compositor with configures.** The compositor re-proposed the output size on every commit of a native Wayland window drawn at another size. Wine's Wayland driver ignores that size for a window that is not maximized or fullscreen, but acknowledges it and commits again, so a windowed app such as the Battle.net launcher under `PROTON_ENABLE_WAYLAND=1` kept the client and compositor in a configure loop. The output size is now re-proposed once per size the window settles on, which still lets nested wlroots compositors adopt it. Covered by the compositor GPU tests on an AMD RX 9070 XT; not yet checked with a live Battle.net session or a real nested wlroots compositor.

## [v0.18.8] - 2026-11-24

### Added

- **Host keyboard layout.** With no `[compositor.keyboard] layout` configured, each stream uses the host's keyboard layout from systemd-localed (what `localectl` shows), with its variant, model and options; `us` when it cannot be read. A configured layout is used as before (from upstream Moonshine, by Hans Gaiser).

### Changed

- **Vulkan Video encoding uses Pixelforge v0.14.0.** Streams share one Vulkan instance for the whole process, so the driver is no longer unloaded and reloaded for every stream; NVIDIA's driver failed to create an instance after about 26 reloads (upstream Moonshine #265). Pyroshine's own changes to Pixelforge are carried forward. v0.14.0 is published on crates.io but not tagged upstream, so it is pinned by commit. Hardware-tested on an AMD RX 9070 XT (Vulkan Video and VA-API, including loss recovery); not yet tested on NVIDIA.
- **The video bitrate leaves room for the rest of the stream.** H.264, HEVC and AV1 are encoded below the client's bitrate, by the FEC share, the audio bitrate and 500 kb/s of packet overhead (as Sunshine does), so the whole stream stays within what the client asked for. PyroWave keeps the requested rate (from upstream Moonshine, by Ryan Bateman).
- **`moonshine-bench` uses its own application unit and PulseAudio socket** (`moonshine-bench.service`, `$XDG_RUNTIME_DIR/moonshine-bench/pulse`) unless `MOONSHINE_APPLICATION_UNIT` names one, so a benchmark no longer ends a running server's session on the same account (from upstream Moonshine).
- **PyroWave has new capability bits.** Upstream moonlight-common-c now uses PyroWave's `ServerCodecModeSupport` bits `0x00800000`/`0x02000000` and `bitStreamFormat` 3 for MPEG-2 and H.263+, so PyroWave moved to `0x10000000` (4:2:0), `0x20000000` (4:4:4), `0x40000000` (HDR10) and `bitStreamFormat` 16. `/serverinfo` still advertises the legacy bits and ANNOUNCE still accepts 3, so Nightjar, Nonary-derived clients and older Pyrolight and PyroDeck releases keep working. See [PyroWave capability bits](PYROWAVE.md#capability-and-negotiation-extension).
- **PyroWave packetizes beside capture and encode.** FEC, encryption and packet building run on their own task, so they overlap the next frame's capture and encode; packet buffers are reused across frames; a chunk woken a little late no longer pushes the rest of its frame past its slot (the remaining chunks are sent up to 4x faster within the frame interval), while real socket backpressure still reschedules at 1x; and the video socket asks for a 2 MiB send buffer, which `net.core.wmem_max` may cap (by Mika Cohen).
- **`pyrowave_queue = "compute"` requests `HIGH` global queue priority**, so PyroWave encodes are not starved behind a GPU-bound game. On AMD this needs `CAP_SYS_NICE`; without it, compute runs at normal priority. `"auto"` stays on the graphics queue at normal priority (by Mika Cohen).
- **The compositor builds each frame's render list without copies**, and skips the HDR source scan on SDR streams (by Mika Cohen).
- **NixOS:** the service runs with `Nice = -10`, best-effort I/O priority 0, `MemoryLow = "512M"` and `CAP_SYS_NICE` (by Mika Cohen).

### Fixed

- **Reference frame invalidation recovers without an IDR.** The first frame after an invalidation is sent as a recovery frame (frame type 5), which Moonlight waits for; before, every invalidation ended in an IDR. Repeated loss reports for a loss already answered are ignored, a static screen re-sends the recovery frame, and when the client leaves the count to the host, Vulkan Video holds 150 ms of reference frames (4 to 16) and predicts from one. Applies to Vulkan Video, VA-API and NVENC (from upstream Moonshine, by Ryan Bateman).
- **`/serverinfo` reports `PairStatus` from the client certificate.** It used the `uniqueid` parameter, which all Moonlight clients send with the same value, so an unpaired client could be told it was paired once any client had paired (from upstream Moonshine, by Hans Gaiser).
- **Colour conversion submits through Pixelforge's queue locks**, so it cannot race the encoder's own submissions to a shared queue.
- **Games using SDL with a long audio buffer have sound.** When an SDL application asked for a mix buffer longer than the 200 ms default, the Pulse server shrank its request below the mix buffer, and SDL, which writes only whole mix buffers, never started; the buffer now grows to hold two of them (up to one second) (by Mika Cohen).

## [v0.18.7] - 2026-11-17

### Added

- **Faugus Launcher games.** A new `faugus` application scanner offers the games in the Faugus Launcher library (native or Flatpak) with their cover art, and starts each in the folder holding its executable, as Faugus' own window does. See [application scanners](CONFIGURATION.md#application_scanner) (from upstream Moonshine, by István Urbán). Checked against a real Faugus 2.5.7 library; a Faugus game has not yet been streamed.
- **Application working directory.** `[[application]]` entries accept `working_directory`, the directory the application and its pre/post commands start in (from upstream Moonshine).

### Changed

- **`moonshine-bench` logs to stderr**, so stdout carries only results such as the `--capabilities` JSON (from upstream Moonshine).
- **COSMIC desktop recipe.** The remote-desktop tip now runs COSMIC on its Wayland backend (`COSMIC_BACKEND = "winit"`), so the desktop follows the stream's resolution instead of staying at 1280x800 (from upstream Moonshine).

## [v0.18.6] - 2026-11-16

### Changed

- **Vulkan Video encoding uses Pixelforge v0.12.1.** H.264 streams now use the deblocking filter, and AV1 streams use CDEF and loop restoration. Pyroshine's own changes to Pixelforge are carried forward; B-frames stay off. Hardware-tested on an AMD RX 9070 XT; not yet tested on NVIDIA.

## [v0.18.5] - 2026-11-13

### Fixed

- **Lost audio packets can be recovered again.** Audio RTP timestamps now advance by the negotiated packet duration instead of the wall clock, so Moonlight clients can rebuild a lost packet from its FEC block (from upstream Moonshine).

## [v0.18.4] - 2026-11-12

### Changed

- **Vulkan Video encoding uses Pixelforge v0.11.0.** H.264, HEVC and AV1 frames go through Pixelforge's new frame submission API; Pyroshine's own changes to it are carried forward (two are now part of Pixelforge). Streams, bitrates and colour signalling are unchanged.
- **PyroWave updated to upstream `a32b05e`.** Decoding is fixed on GPUs whose subgroups are narrower than 16 lanes (such as Mali); Pyrolight builds its decoder from this source.

### Fixed

- A capture whose render fence hangs up without signalling now fails at once instead of waiting out its timeout.
- `moonshine-bench` exits with a failure when a run encoded no frames.

## [v0.18.3] - 2026-11-04

### Fixed

- **No stream audio from SDL and OpenAL applications in Game Mode.** Applications whose audio library prefers PipeWire (SDL3 and SDL2 games, emulators such as Eden and its AppImage forks, OpenMW and other OpenAL Soft programs) played on the host's speakers and showed the host's devices instead of the stream's output. Game Mode applications now reach only Pyroshine's audio server, so their sound reaches the client.

## [v0.18.2] - 2026-11-04

### Fixed

- **Steam overlay cut off over windowed applications.** In Game Mode, an application whose window is smaller than the stream (a windowed game or launcher) is scaled up to fill it, and the Steam overlay and notifications were enlarged with it, cropping their edges and offsetting clicks. They now keep their own scale, as in gamescope, and the pointer follows the overlay while it is open.

## [v0.18.1] - 2026-11-03

First stable 0.18 release; it collects the changes from v0.18.0-prerelease.1 to v0.18.0-prerelease.5.

### Added

- **Web management interface.** Manage Pyroshine in a browser at `http://127.0.0.1:47990/`, the same on a desktop or a headless host: dashboard, applications, library, clients and pairing, session history, settings, diagnostics, update checks and maintenance, live and usable on phones. Sign in with an administrator password set with `pyroshine web setup`. Reach it from another computer through an SSH tunnel or over HTTPS. **Restart now** applies saved settings without a terminal. See [Web interface and tray](MANAGEMENT.md).
- **Desktop tray.** While you are signed in to a desktop, the service shows a status icon with session details, **End Session** and pairing notifications that open the matching web page. Headless hosts never start it; `[management] tray = false` turns it off.
- **Session history.** Each session records the application, client, mode, codec, HDR, encoder, disconnects and a performance summary compared with the previous session (`[history]`, 90 days by default).
- **Desktop Mode** (preview). Stream your existing KDE Plasma or GNOME Wayland desktop on a client-sized virtual display, with remote-only audio, input authorization, per-client UI scale, reconnect grace and automatic restoration of your physical displays. HDR requests fall back to SDR. Manage it from the Dashboard or `pyroshine desktop status|authorize|restore`. Games keep using isolated sessions. Streaming acceptance on physical KDE and GNOME hosts is still in progress. See [Desktop Mode](DESKTOP_MODE.md).
- **Client microphone.** Pyrolight and Nightjar can send their microphone to the host (Apollo's microphone stream, UDP port 48001). Game Mode applications get it as their default input device; in Desktop Mode it appears as **Pyroshine client microphone**. Lost packets are recovered from Opus error correction or concealed, and the delay stays within about 120 ms. On by default; turn it off with [`[stream.audio] microphone`](CONFIGURATION.md#streamaudio). Open UDP port 48001 in a firewall that limits the streaming ports.
- **H.264, HEVC and AV1 on Intel GPUs.** Profiles that Vulkan Video cannot encode now use VA-API (`intel-media-driver`) or NVENC on the same GPU. An Arc B390 now offers H.264, HEVC (including Main 10 and 4:4:4) and AV1; a UHD 730 offers H.264 and HEVC. Choose encoders with `stream.video.encoder`. These encoders pass GPU tests but have not yet been tested with a real client. See [GPU compatibility](GPU_COMPATIBILITY.md).
- **Full error correction for PyroWave above 1 Gb/s** with Pyrolight. A frame could use only four error-correction blocks, so at 4K120 the configured 20% parity shrank to 3% at 1.3 Gb/s and disappeared above about 1.4 Gb/s. Pyrolight now negotiates up to sixteen blocks per frame and keeps the configured protection up to about 4.6 MB per frame; Moonlight, Nightjar and older Pyrolight releases keep the previous format. The parity now counts toward the network load (1.3 Gb/s PyroWave at 20% is about 1.6 Gb/s of UDP payload), so leave headroom on the link. The pipeline log and `moonshine-bench` report the effective parity.
- **Automatic game library.** Installed, removed and renamed games reach clients without a restart; Pyroshine watches each launcher and rescans only the one that changed (`[library]`). The **Library** page searches, filters, hides and rescans games and shows each launcher's status. See [`[library]`](CONFIGURATION.md#library).
- **More game sources.** Discover Bottles games (native or Flatpak) and non-Steam games added to the host's Steam library, with their artwork and launch options. See [application scanners](CONFIGURATION.md#application_scanner).
- **Environment variables per application.** Applications and scanners accept an [`env`](CONFIGURATION.md#application) table, for example `env = { COSMIC_BACKEND = "winit" }`; its variables override the ones Pyroshine sets. The web interface edits it under each entry's advanced settings, and invalid variable names are rejected. Ported from Moonshine.
- **UDP bandwidth calibration** for every codec. Paired clients such as Pyrolight measure loss and queueing through the real video sender and get a conservative bitrate suggestion; nothing changes automatically. See Bandwidth calibration.
- **Live bitrate changes.** Clients can change their stream's bitrate without reconnecting (`GET /bitrate`), as Vibepollo and Foundation Sunshine define. Nightjar's stream menu and automatic bitrate now work. See [Client integration](CLIENT_INTEGRATION.md#live-bitrate).
- **Nightjar support** for VRR, live bitrate and fractional refresh rates through the Vibepollo extensions; launching a different application asks the client to confirm instead of failing. See [Client integration](CLIENT_INTEGRATION.md#vibepollo-extensions).
- **PyroDeck support.** The app list reports each game's launcher identity (such as `steam:892970`), `/serverinfo` reports what Steam says about a streamed game (launching, updating, running or exited), and cancellation can name the expected application; `/serverinfo` advertises that check as `<PyroshineConditionalCancel>1</PyroshineConditionalCancel>` so clients never send it to a host that would ignore it. See Client integration.
- **Optional frame limiting** of launched games (`[frame_limit]`, off by default) to the stream's or a fixed frame rate, through Proton's limiters or MangoHud, globally or per application. See [`[frame_limit]`](CONFIGURATION.md#frame_limit).
- **Slow down a game nobody is watching** (opt-in). [`[compositor] detached_frame_rate`](CONFIGURATION.md#compositor) sets the frame rate most games are paced to while no client is connected; a returning client gets the full rate immediately.
- **Developer tools.** `moonshine-library` reports what each launcher scan finds; `moonshine-bench --json`, `--capabilities` and `--encoder`, `scripts/bench_results.py` and `scripts/hardware_tests.py` record and compare hardware results. See [testing](TESTING.md).

### Changed

- **Lower latency with demanding games** for H.264, HEVC and AV1. Frames no longer wait for the game's next frame before they are encoded: at 4K60 behind a GPU-bound game the server-side delay drops from 14 ms to under 6 ms. With GPU headroom each frame costs about 0.3 ms more.
- **PyroWave keeps its frame rate** when encoding is slow (an RTX 3080 at idle clocks went from 41 to 60 FPS at 4K60) and at high bitrates, where the next frame is now captured and encoded while the previous one is still being sent. A game that saturates the GPU still holds PyroWave at about half the frame rate.
- **Stable application IDs.** Discovered games keep the ID clients know across renames, reinstalls and restarts; upgrading keeps the current IDs.
- **Each game is offered once.** Duplicates from desktop shortcuts or two launchers are merged, a manual `[[application]]` with a discovered title replaces it, and equal titles from different launchers are labeled, for example `Hades (Steam)`. Games from a library that cannot be read (an unmounted drive, a half-written file) stay offered for up to seven days.
- More box art (Steam custom, capsule and header art and Lutris banners), cached and no longer decoded on network threads. A 2,000-game Steam library scans in about 40 ms at startup.
- A Steam launch is refused with a clear error while another Steam client of the same user is running on the host, instead of the game opening on the host's desktop. See [Close a desktop Steam before streaming Steam](TIPS.md#close-a-desktop-steam-before-streaming-steam).
- The health check explains every codec profile it does not offer and names the encoder in use. See [GPU compatibility](GPU_COMPATIBILITY.md).
- **Less GPU memory.** Composition buffers exist only while frames need composition; VA-API and NVENC allocate one fewer input frame; encoders release the game's buffers while no client is connected, and the video encoder itself after a minute without one (a client returning after that waits up to about a second for its first frame).
- **Less CPU and idle work.** Video error correction uses a few dedicated threads per stream (a quarter of the CPU threads, 1 to 4, or [`fec_threads`](CONFIGURATION.md#streamvideo)), halving Pyroshine's CPU use at PyroWave 4K120 on a 16-thread CPU. The encoder sleeps while no client is connected, and a reconnecting client gets its first frame sooner (PyroWave 4K60: 23 ms instead of 42 ms).
- Composited frames (for example with the Steam overlay open) no longer block the compositor while the GPU finishes them, which behind a GPU-bound game took about 11 ms per frame.
- The service returns memory to the system after each session and stays near 80 MiB instead of growing by about 12 MiB per session.
- PyroWave is built from upstream [Themaister/pyrowave](https://github.com/Themaister/pyrowave) with a vendored patch series. Upstream rate-control fixes keep low-bitrate streams from losing color. The bitstream and C API are unchanged. See [PyroWave](PYROWAVE.md#pinned-dependency).
- Pixelforge is updated to v0.10.0; H.264, HEVC and AV1 conversion uses a dedicated compute queue where available.
- CI also runs on pushes and pull requests to `version-*` release branches.

### Fixed

- **Color and HDR**
  - SDR with H.264, HEVC and AV1 no longer looks darker than PyroWave; streams are now marked sRGB.
  - Near-black shades no longer shift when a gamma 2.2 surface switches between direct capture and composition.
  - Changed HDR metadata reaches H.264, HEVC and AV1 streams immediately instead of at the next key frame.
  - HDR content without a declared mastering display reports the standard 1000-nit HDR10 fallback.
  - 4:2:0 chroma is no longer shifted half a pixel, and SDR content in PyroWave HDR10 uses 203-nit white.
- **Clients**
  - Moonlight on iOS no longer fails with "A TLS error caused the secure connection to fail".
  - Nightjar: PyroWave HDR streams are no longer much darker than HEVC or AV1, 10-bit SDR no longer streams as HDR10, and PyroWave works with limited range.
  - Artemis on fractional refresh-rate displays (59.94 Hz, 119.88 Hz) no longer streams at a wrong frame rate.
  - Reconnecting after backing out of a session before it connected no longer fails with "Failed to update session keys".
- **Audio and input**
  - Applications at 44.1 kHz no longer sound robotic.
  - Audio is no longer corrupted after reconnecting with a different speaker configuration.
  - Typing on Steam's on-screen keyboard no longer makes games stutter.
- **Encoding and GPUs**
  - Pyroshine starts on GPUs without Vulkan Video encode and offers PyroWave there.
  - Profiles the GPU cannot encode at a constant bitrate are no longer advertised.
  - Encoder padding is no longer sent, and bitrates above a profile's limit are capped.
  - A GPU that stops responding during an H.264, HEVC or AV1 stream ends the stream with an error after 5 seconds instead of hanging the video encoder.
  - Games streamed without composition no longer keep their old swapchain buffers (about 500 MiB at 4K) in GPU memory for the rest of the session.
- **Sessions**
  - Ending a stream on NVIDIA no longer hangs the service.
  - A session stops promptly when the client leaves right after a launch.
  - A streamed application keeps running through `systemctl daemon-reload`.
  - Pyroshine starts in containers and sandboxes that block `kcmp(2)`, such as Podman and Flatpak.
- **Library**
  - Two applications with the same title no longer launch the same one.
  - Desktop-entry overrides and `Hidden=true` are honored.

### Removed

- The GTK desktop app (`pyroshine-ui`, `pyroshine-ui-bin`). The web interface and the server's tray replace it, and `pyroshine` (`pyroshine-bin`) replaces it on upgrade.
- The host-local pairing page (`/pin`), which accepted a PIN from any local process. Pair in the web interface or with `pyroshine pair`.

## [v0.17.6] - 2026-10-14

### Changed

- Build PyroWave from fork revision `b09e136`, which includes the fragment-path decoder fix merged from upstream and establishes GPU completion on encode failures (see Fixed). The bitstream and C API 1.1.0 are unchanged.
- Lower H.264, HEVC and AV1 latency when the encoder or the network is the bottleneck. The conventional pipeline now keeps at most two frames between encode submission and socket send instead of three, and starts the next capture as soon as a frame completes instead of up to one frame interval later. On an RTX 3080 streaming incompressible 4K content at 240 FPS, median frame age fell from 12.4 to 8.0 ms (99th percentile 14.6 to 9.8 ms) at 2.6% fewer frames; behind a link slower than the stream bitrate, median frame age fell by 40–43% on an RTX 3080 and an RX 9070 XT at an unchanged frame rate. Unsaturated streams and game frame rates are unchanged.
- Redact **Copy diagnostics**. The home directory, user and host names, the server name, client names and IDs, certificate fingerprints, UUIDs and IP addresses are replaced with placeholders, as in support bundles.
- Collect stream statistics while a client streams even when the desktop app is closed, so a support bundle collected afterwards includes them. Summarizing costs one wakeup every 250 ms and one GPU reading per second on a blocking thread; the media path is unchanged.

### Added

- Add `pyroshine diag`, which writes a redacted support bundle (`.tar.gz`) for bug reports on hosts without the desktop app: the diagnostic report, the last two minutes of stream statistics, host and GPU details, the configuration, the service status and log, and `vulkaninfo --summary`. Without a reachable server it collects what it can itself and runs the health check when no server is running. The desktop app saves the same bundle with **Diagnostics → Save support bundle**.
- Show the capture GPU while streaming. The dashboard's **GPU** section reports how busy the GPU and its video encoder are, clocks, temperature, power, video memory, and the GPU time the game and Pyroshine each used, from the kernel's sensors and per-process DRM usage. On NVIDIA it reads the driver's NVML library, which names each side's processes and video memory but samples a process's busy time only while it is busy. **Diagnosis** uses them: a slow encoder names a saturated encode engine or a GPU kept busy by the game, and a fully busy GPU that costs frames is reported with each side's share.

### Fixed

- Never release a captured buffer that PyroWave may still read. A PyroWave frame that failed after its scaling pass was queued (for example when a buffer could not be allocated) left that pass to run with the next frame, after the compositor had reused the buffer; on an RX 9070 XT a test reproduction lost the GPU. A failed wait for the GPU was also reported as success. Such failures now wait for the queued work, and a wait that fails ends the stream without releasing the buffer.
- Route game and application audio to the right speakers. Surround streams whose channel order differs from the sink's (ALSA's 5.1 order puts the rear speakers before center and LFE) and streams with fewer channels (quadraphonic rears played on center and LFE) were mapped by channel index; they now follow the stream's speaker positions, folding missing speakers into their neighbours. Stereo output keeps its ITU-R BS.775 downmix.
- Finish audio drains. An application that drained a stream holding less than one 5 ms tick of audio, or nothing, waited forever (players that drain before closing hung on exit), and a completed drain deleted the stream, so further writes failed. Drains now play the remaining audio, are answered once, and keep the stream; deleting a stream with a drain pending answers the drain with an error, as PulseAudio does. An underrun is reported to the client once instead of every tick.
- Keep a session running when systemd cannot be asked about its application. A failed or timed-out query of the application's state was taken as the application having exited, which ended the session (or rejected the launch) while the game was still running. Queries are retried briefly, and the session follows the application's signals until systemd answers.
- Report a failed application stop as a failure. When the application's termination could not be established during teardown, the last stop was recorded as completed and no problem event was published; it is now an error saying the application could not be confirmed stopped, distinct from a teardown that exceeded its deadline.
- Make stream statistics windows one second long. About half of them lasted 1.25 s because a window ended only at the first 250 ms tick after one second; rates were correct, but the dashboard updated unevenly.

## [v0.17.5] - 2026-10-13

### Added

- Explain why a launch fails. Moonlight and Pyrolight show the cause in their error dialog instead of "check Moonshine logs": a missing command, a failed hook, a UDP port held by another program, a compositor that cannot start, or an application that exits during launch with its exit status or signal, each with what to change. An application that exits cleanly right away is explained as a hand-off to an already-running instance.
- Name what ended a session. The dashboard shows the application's exit status or crash signal and how long after launch it ended, or the encoder failure (GPU device loss, an encoder that cannot be created for the stream) that stopped the stream. A crash or a failing exit within 30 seconds of launch is reported as unexpected.
- List recent problems in the desktop app. **Diagnostics → Recent problems** keeps the last 50 rejected launches, refused stream requests (for example a codec, 4:4:4 or HDR combination the GPU did not pass, with the profiles that work) and unexpected stops, with their causes and fixes. Clients see refused stream requests only as an RTSP status code.
- Diagnose streams on the host. While streaming, the dashboard's **Diagnosis** names what limits the stream (a slow encoder, a game rendering below the stream rate, skipped frames, socket failures, packets the network could not carry, high pipeline latency, composited frames or uneven frame times), with the numbers and what to change. **Settings → Diagnostics → Informational findings** hides the informational ones and keeps warnings.
- Show the capture path. The dashboard reports whether frames are exported directly from the game, directly with the cursor or a notification drawn by the encoder, or composited, and the main reason for composition (for example scaling, the Steam overlay or a CPU-rendered application), plus the encoder backend and GPU.
- Check color conversion at startup. The health check runs the stream converter's known-answer test for each output format a verified profile needs, so a GPU or driver that converts with wrong colors (as behind the green video in [#11](https://github.com/karsyboy/pyroshine/issues/11)) is reported before any client connects, and the affected profiles are no longer offered to clients. A stream stopped by the same test now says the conversion produced wrong colors and asks for a bug report, instead of suggesting a retry.
- Re-run the host checks from the desktop app without restarting Pyroshine. Each failed check shows its fix. While a session streams the GPU probes are not repeated, and the server's own ports are not treated as conflicts. **Copy diagnostics** copies the checks, session, statistics and recent problems as one JSON report.

### Changed

- Update the server's Rust dependencies to their current releases, including the new major versions of aes-gcm, sdp-types, libloading, mdns-sd, opus and dirs. Streaming, pairing and discovery behavior is unchanged.
- Name the `pyroshine` group (NixOS: `moonshine`) in the healthcheck's sleep-inhibit hint instead of the upstream `moonshine` group.
- Propose vendored dependency updates automatically. A daily workflow regenerates Inputtino or Pixelforge on a new upstream revision with the existing patch series and opens a pull request for review, or an issue when a patch no longer applies. Dependabot proposes Cargo, npm and GitHub Actions updates weekly.

### Fixed

- Keep Steam Big Picture's selection highlight after returning from a game. The selected Play button (green), game settings and Steam Input icons could show no highlight, often after exiting a game from the Steam overlay, while controller navigation still worked. The compositor moved keyboard focus from Steam's browser window back to its outer window, and left the overlay below the game for X pointer purposes, so the browser stopped counting as active. Focus inside Big Picture is now kept, and the window that takes input is raised for X as well, as in gamescope.
- Export most applications' frames directly on NVIDIA instead of compositing every frame. Vulkan and X11 applications (including Proton and DXVK games) chose a compressed NVIDIA buffer layout that the encoder cannot read, so only native Wayland OpenGL was exported directly. The compositor now asks applications to prefer the layouts the encoder reads. On an RTX 3080 at 720p this removed about 1.4 ms of capture delay and 0.25 ms of GPU time per frame; AMD (RX 9070 XT) already exported these applications directly.

## [v0.17.4] - 2026-10-12

### Changed

- Use the configured capture GPU for Vulkan encoding on multi-GPU systems without requiring Vulkan adapter reordering. Match the opened DRM render node, with PCI identity fallback, and fail setup if that GPU is unavailable or incompatible.
- Validate stream sizes against Pixelforge's shared encoder capabilities and actual input-image bounds before conversion, preserving the NVIDIA width padding and AV1 minimum-size guard.
- Maintain Inputtino and Pixelforge as pinned sources with reproducible patch series and CI checks for vendor drift and dependency pins.
- Reject odd widths or heights for H.264/HEVC 4:2:0 with a clear error; use an even size, supported 4:4:4, or AV1. Also reject AV1 frames below the GPU's minimum coded size to avoid AMD encoder hangs.
- Reorganize user documentation around Install → Start → Pair → Play, with GUI pairing recommended, native terminal pairing and browser fallback, platform compatibility notes and first-run troubleshooting. Correct healthcheck ordering, request-specific pairing links and configuration guidance without changing server behavior.

### Fixed

- Fix flashing black NVIDIA-encoded HEVC 4:4:4 video on Intel hardware decoders in Pyrolight and Moonlight by declaring the correct 8-bit or 10-bit Main 4:4:4 profile constraints.
- Fix sheared colors in NVIDIA HEVC 8-bit 4:4:4 streams at widths such as 1360, 1440 and 2400 by aligning encoder input-image widths to 64 texels while retaining the negotiated picture size.
- Prevent blank PyroWave video from capture buffers whose DMA-BUF modifiers NVIDIA's Vulkan driver cannot import. Capture uses formats supported by both EGL and Vulkan; unsupported fullscreen buffers and late overlays use GLES composition, and incompatible GBM allocations fail setup with a clear error.
- Correct PyroWave DMA-BUF image creation by supplying its external-memory information only once.
- Preserve Vulkan error codes through encoder operations so device loss reliably ends the session instead of depending on driver error wording.
- Stop sending AMD-encoded streams at the full negotiated bitrate regardless of content. In CBR mode the RADV encoder pads every H.264, HEVC and AV1 frame to the per-frame bit budget with filler data, which made up over 95% of a static desktop's video traffic; the padding is now removed before packetization. Decoded video is unchanged.
- Fix NVIDIA 8-bit 4:4:4 H.264/HEVC streams at widths such as 1360, 1440 and 2400 losing the GPU (`ERROR_DEVICE_LOST`, kernel Xid 31) or showing corrupted chroma blocks that grew until the next keyframe. The encoder wrote reconstructed reference pictures past the end of their images; reference images now use the same 64-texel-aligned width as input images.
- Encode the last row of AV1 streams whose height is odd (for example 1365x767) on AMD instead of a black line visible in clients that ignore AV1's render size. Frames are now coded on the GPU's AV1 picture grid with the replicated frame edge.
- Order each encoder reference-picture write after its preceding layout transition and previous encode, removing a synchronization hazard reported by Vulkan validation on AMD and NVIDIA.
- Address dark green, vertically striped H.264/HEVC/AV1 video reported on an RTX 5070 Ti since v0.17.0-beta-11 ([#11](https://github.com/karsyboy/pyroshine/issues/11)). Replace dynamically indexed pixel arrays in the RGB-to-YCbCr shader with explicit sample writes to avoid corrupted chroma. Confirmation on the affected Blackwell GPU is still pending.
- Keep late cursor and notification composition at every codec-supported stream size, including widths not divisible by four and supported odd sizes. Replicate frame-edge pixels into codec-block padding instead of leaving black-green borders.
- Round YCbCr samples to nearest instead of truncating, keeping full-range neutral chroma at 128 (512 at 10 bits) and removing the slight green bias.
- Read 10-bit ARGB/XRGB2101010 buffers with their correct channel layout in H.264/HEVC/AV1 streams. Composite unsupported fullscreen formats, such as NV12, instead of interpreting them as 8-bit RGB.

### Added

- Add `pyroshine pair` for interactive pairing from the host terminal or SSH. It verifies the requester, submits the PIN through the existing same-user management interface, and confirms the exact request completed. `--name` optionally labels the device; no GUI, browser or token copying is needed.
- Check RGB-to-YCbCr conversion against an independent CPU reference on the selected GPU whenever a converter is created. Incorrect test-pattern output stops stream setup with the affected plane and position instead of allowing corrupted colors through.

## [v0.17.3] - 2026-10-09

### Added

- Choose the audio quality: Pyrolight's **Audio quality** setting requests Standard, High or Maximum per stream (`x-moonshine-audio.quality`), and `[stream.audio] quality` sets it for other clients. Stereo streams at 96, 256 or 512 kbit/s, 5.1 at 256, 512 or 768 kbit/s and 7.1 at 450, 768 or 1024 kbit/s. Moonlight clients previously always received 96 kbit/s stereo; every client decodes the higher bitrates. The default stays Standard.
- Show the client's audio stream on the desktop app's dashboard: an **Audio** card with the channel layout, audio quality and whether the client requested it or the host default applied, the encoded Opus bitrate (after the packet-size limit), the Opus stream layout, sample rate, packet duration and encryption.

### Fixed

- Keep application audio playing after a client reconnects. The embedded PulseAudio server discarded a client's outstanding write credit when a reconnect emptied its stream, so some clients (Chromium-based audio such as Steam Big Picture's UI) ended up a few milliseconds short of the prebuffer and stopped writing. The stream then stayed silent, on any client, until another reconnect. Request accounting now matches PulseAudio across reconnects, underruns, cork/uncork and flushes.

## [v0.17.2] - 2026-10-08

### Added

- Show frame pacing on the desktop app's dashboard while a client streams: whether frames are captured as the game presents them (VRR capture) or on the refresh clock, the game's frame rate and frame times (median, p95, p99, max) as sent to the client, the share of uneven frame times, and the delay from new content to capture.
- Capture each new frame as the application presents it for clients that request VRR presentation (`clientVrrRequested`, sent by Pyrolight with VRR enabled), at up to the stream's frame rate. Games that do not run at exactly the stream rate are no longer quantized onto the refresh grid: a 90 FPS game on a 120 FPS stream was delivered as alternating 8.3/16.7 ms frames and now keeps its 11.1 ms cadence. Standard clients keep fixed refresh pacing; `[compositor] vrr_capture = "off"` disables it.
- Add `--vrr` and `--rtp-trace` to `moonshine-bench`, and honor `MOONSHINE_APPLICATION_UNIT` so a benchmark can run beside a live service without replacing its session.
- Publish `pyroshine-bin` and `pyroshine-ui-bin` in the signed `[pyrowave]` pacman repository (`karsyboy/pyrowave-packages`), so Arch Linux and CachyOS hosts install Pyroshine with pacman and upgrade it with `pacman -Syu`.

### Changed

- Derive RTP timestamps from each frame's content time, as Sunshine does, instead of from the frame count and negotiated frame rate. Skipped captures and games below the stream rate no longer make the RTP timeline run faster than real time, so clients can learn the source cadence.
- Require PyroWave C API 1.1 (fork revision `689854d`), which merges upstream's API 1.0 and frozen bitstream v1. The bundled library is now `libpyrowave-shared.so.1` and the portable installer removes the old `.so.0`. The wire format is unchanged, so existing Pyrolight clients keep working.

### Fixed

- Make the native packages depend on the Vulkan loader (`vulkan-icd-loader`, `libvulkan1`, `vulkan-loader`), which the server loads at runtime for capture and encoding but the packages did not declare.

## [v0.17.1] - 2026-10-07

### Fixed

- Resize the running application's windows when a resuming client requests a different resolution. Previously only the compositor output changed: Steam Big Picture and fullscreen X11 games kept rendering at the previous client's resolution and were scaled into the new stream.

## [v0.17.0] - 2026-10-06

Consolidates the v0.17.0-beta.1 through v0.17.0-beta.15 pre-releases and the
fixes made after them. Before upgrading, read [upgrade migration](NATIVE_PRESENTATION.md#upgrade-migration)
for the removed Vulkan layer, and check application `pre_command`/`post_command`
hooks and listener ports against the stricter configuration checks below.

### Added

- Add the optional `pyroshine-ui` desktop app and package: a tray icon showing whether a client is streaming, the session is retained without a client, or a client waits to pair; pairing notifications with PIN approval and rejection; paired-client naming and revocation; a settings editor for every `config.toml` setting; a stream dashboard with one-second statistics and the compositor's current foreground application; and diagnostics. It manages, but never starts or stops, the service. See [Desktop app](MANAGEMENT.md).
- Add a local management interface on the service user's D-Bus session bus (`io.github.karsyboy.Pyroshine`), used by the desktop app. Pyroshine runs unchanged without it or without a graphical session. Newly paired clients record an optional operator name and pairing time in `state.toml`.
- Preserve explicitly identified Xbox Elite Series 1/2 (four native grip events), classic Steam Controller and Steam Deck models in automatic gamepad emulation, including motion and Deck touch events when the client supplies them.
- Add `--cycles`, `--reconnect-cycles` and `--cursor static|moving` to `moonshine-bench` for repeated launch/stop and reconnect acceptance on real hardware and for measuring cursor capture paths.
- Report capture cadence with `log_stats`: interval percentiles, lateness against the refresh deadline, refresh versus deferred captures, and client and game commit coverage.

### Changed

- Keep the running application when a client disappears. `[stream].timeout` now only retires a silent client, as a clean disconnect does: held input is released and media paused while the session waits, without a deadline, for a resume. Quitting from Moonlight or the application exiting still ends the session.
- Stop capturing, converting and encoding video and audio while no client is connected to a retained session; the game keeps running, and the first frame after reconnecting is a keyframe of the current scene.
- Applications present on their actual Wayland/XWayland surfaces, and native Wayland color management (including parametric scRGB) owns HDR declarations and mastering metadata. Clean surfaces keep direct DMA-BUF export.
- Convert H.264/HEVC/AV1 input with a Pyroshine-owned compute shader, on the dedicated compute queue by default (`[stream.video] conversion_queue`). 4K NV12 conversion measured 73 µs of GPU time against about 200 µs with Pixelforge's converter on an RX 9070 XT; Pixelforge remains the fallback for widths that are not a multiple of four or odd heights.
- Keep fullscreen games on the direct-export path while the cursor or a Steam notification is visible, compositing them in the conversion shader or PyroWave scaler. At 4K120 HDR 4:4:4 PyroWave with a moving cursor this halved Pyroshine's graphics-engine time.
- Latch a surface commit only once its DMA-BUF has finished rendering, so the encoder no longer stalls behind a GPU-bound game. `MOONSHINE_DISABLE_READY_LATCH=1` restores immediate latching for diagnosis.
- Require PyroWave C API 0.9 (fork revision `4cff786`); the 4:4:4 payload fix is now part of the fork and `nix/patches/pyrowave-444-payload.patch` is removed.
- Packetize FEC blocks into one sender-owned allocation without the output-shard assembly copy, and packetize encrypted frames of 128 KiB or more off the shared runtime worker.
- Give session teardown an end-to-end deadline of 16 seconds (6 for stopping the application). If it is exceeded, new sessions are refused and Pyroshine exits so its service manager can restart it.
- Reject at startup a bind `address` that is not an IP address, TCP or UDP listeners sharing a port, a listener port of 0, a `[stream].timeout` outside 1–86400 seconds, and `pre_command`/`post_command` entries that are empty or whose executable cannot be found (previously silently dropped).
- With video encryption, `max_packet_size` also covers the 32-byte encryption prefix, so the datagram stays at `max_packet_size + 16` bytes as documented.
- Configuration saved from the desktop app is validated first, edits only the changed settings (keeping comments and formatting), refuses to overwrite a file changed since it was loaded, and is replaced atomically. A restart is still required to apply it. The server skips its own pairing notification while the desktop app runs.
- Report hardware-dependent tests as ignored instead of passing without executing; CI runs the pinned PyroWave FFI check explicitly.

### Removed

- Remove the custom Vulkan implicit layer (XWayland bypass and frame limiter), private presentation protocols and XWayland content replacement. Legacy XWayland HDR that relied on interception is unsupported, and `STEAM_GAMESCOPE_DYNAMIC_FPSLIMITER` and `STEAM_GAMESCOPE_HDR_SUPPORTED` are no longer set. Applications whose environment still selects the layer or its variables are refused with a diagnostic.

### Fixed

- Start video and audio reliably when the client's start signal arrives before both pipelines are waiting. Duplicate or early PLAYs, or a PLAY racing a reconnect, no longer stop the retained application or leave the stream paused.
- Finish the whole teardown (application unit, stream workers, sockets, UDP ports and the PulseAudio socket) before reporting a session idle, and only once the application unit's processes are gone; a new launch waits for it. Stopping also cancels a launch, stream start or reconnect in progress, a timed-out launch no longer leaves its unit running, and SIGTERM/SIGINT wait for the application to stop.
- Stop each finished session from leaking its XWayland server, display lock and connections, and take ownership of the XWayland process reliably so its exit is bounded at teardown.
- End the session when a video encoder or GPU device stops working instead of logging a failure for every frame; recoverable failures drop the frame and request an IDR. Captured frames own their DMA-BUF descriptors, so shutdown, resolution changes or buffer release can no longer hand the encoder a closed or reused descriptor.
- Verify that capture and the Vulkan encoder/import use the same GPU before advertising capabilities or launching, with actionable diagnostics for unvalidated cross-device paths.
- Resume a retained session whose client disconnected after PLAY but before the stream started. End the session when a reconnect cannot pause its media or its reconfiguration fails, instead of continuing with partially changed settings.
- Leave the live virtual output untouched on reconnects that change only codec, bitrate, chroma, bit depth or transport, and apply the resolution, refresh rate and HDR mode negotiated in the first ANNOUNCE to the compositor when they differ from the launch request.
- Pause audio on every disconnect and reconnect, and resume it with keys, PCM generation, Opus, RTP/FEC and settings committed together while keeping the application's PulseAudio connections.
- Release held keys, buttons, touch/pen contacts and queued text, neutralize controllers and retire old feedback when the control peer disconnects or is replaced. Virtual controllers stay plugged in across reconnects, which also removes the stutter from Steam raising its overlay after each reconnect.
- Keep controller input and session shutdown responsive while a client is slow to accept rumble, LED, trigger or motion feedback, and stop virtual controllers' background threads before their devices are destroyed.
- Send the current picture when a keyframe is requested on a static screen with H.264, HEVC or AV1, instead of a stale or garbage frame until the scene changes.
- Keep video capture on the virtual display's refresh deadlines when the encoder finishes after a refresh tick; at 2880x1920@120 up to 88% of gameplay captures previously drifted off the grid.
- Encode correct chroma for 8-bit 4:4:4 H.264/HEVC/AV1.
- Hold conventional video admission through UDP completion or discard, including IDR replays; interrupt blocked sends on pause, aggregate transport errors and rebase fallback pacing after socket stalls.
- Validate resolution, refresh rate, packet size, bitrate, audio channel count and packet duration in launch, resume and ANNOUNCE before reconfiguring anything, replying with the rejected value; unsupported audio settings no longer fall back to 5 ms stereo. Malformed SDP lines receive 400 Bad Request and malformed control messages are dropped, instead of panicking or ending the session.
- Bound HTTP, HTTPS and RTSP connections in number, size and duration, so a client stalling its TLS handshake no longer blocks others, and bound and expire pending pairing transactions.
- Answer PulseAudio clients with invalid stream parameters with an error instead of crashing the audio server, remove clients that close mid-request instead of spinning a CPU core, and stop a flooding client from starving others or the capture clock.
- Fit 10 ms high-quality surround audio within Moonlight's 1400-byte receive limit, and stop audio encryption overflowing for key IDs near the 32-bit limit.
- Restore Proton games that minimize themselves for the Steam overlay (for example Grim Dawn, which stayed black): iconic requests are acknowledged, a window regaining keyboard focus is made normal again, and the game keeps focus when Steam's windows take X keyboard focus.
- Stop Steam overlays and notifications that are destroyed without an unmap, or hidden by opacity, from staying painted above the game or keeping its input.
- Keep Steam's controller settings visible over native Wayland Proton games (`PROTON_ENABLE_WAYLAND=1`), and describe native Wayland windows accurately to Steam. Some Proton builds disable Steam Input with their Wayland driver; see [native presentation](NATIVE_PRESENTATION.md#wine-and-proton).
- Stop the cursor flashing while a game moves it with a controller.
- Never let an asynchronous X11 error from a vanished window terminate the server.
- Reconnect the desktop app automatically when its first attach to the service fails, explaining an incompatible or inaccessible service, and follow a different client resuming a retained session in the dashboard and tray.
- Stop `moonshine-bench` runs ending after one minute.

### Security

- Accept pairing approval (`/pin`, `/submit-pin`) only from the host itself. The PIN applies only to the pending request shown, which lists the requester address and certificate fingerprint, and unapproved requests expire after five minutes. A non-loopback `address` gets an additional loopback-only approval listener.
- Bind RTSP negotiation, media endpoint discovery and the control connection to the paired client and its latest `/launch` or `/resume`, with per-session ping and connect payloads for clients supporting Moonlight's session-ID extension. Control messages are accepted only from the peer authenticated with the current session key.
- Stop sending video to a client as soon as another client's `/resume` replaces its authorization. A discovery PING can no longer redirect media before PLAY, and a reconnect PLAY overtaken by a newer `/resume` can no longer activate with mixed keys or settings.
- Require an exact 16-byte `rikey` and 32-bit `rikeyid` for `/launch` and `/resume`, rejecting malformed keys before any state changes. AES-GCM nonces belong to the key, so no (key, nonce) pair is reused across reconfiguration, reconnects or later sessions, and counter exhaustion stops sending instead of wrapping.
- Generate TLS identities with owner-only files and durable, interruption-safe publication, keeping existing administrator-managed identities.
- Commit pairing trust atomically, with durable host-authorized and HTTPS self-revocation that also ends the revoked client's active session.
- Answer unsupported feature-report queries on a virtual DualSense or DualSense Edge with an error instead of reading past the reply buffer, which a local HID reader could use to crash the server.

## [v0.16.15] - 2026-10-01

### Fixed

- Keep capture and application frame callbacks on the same refresh clock through pacing stalls and reconnects, instead of retaining a shifted capture phase after missed slots.
- Pause video delivery on client disconnect and require an acknowledged encoder/transport epoch on every reconnect, preventing old paced PyroWave frames from entering a resumed or changed-codec stream.

## [v0.16.14] - 2026-10-01

### Added

- Explicit Nonary/Vibepollo record transport negotiation using the verified PyroWave block-format family, while retaining the single native wire-v1 frame/packetizer/FEC path and pinned C API 0.7.0.
- Paired HTTPS clients can discover and run a bounded 32 MiB bandwidth probe when no session is active; advertise routed physical Ethernet capacity when known.
- Configurable disabled, legacy Back hold, and recommended Back+Start Guide shortcuts; existing nonzero `hold_ms` configurations retain their legacy behavior.

### Fixed

- Accept Nonary's PyroWave record ANNOUNCE capabilities instead of requiring its client to claim native wire-v1. Reject unknown revisions and contradictory protocol/profile attributes with a compatibility reason.
- Preserve real Select holds with Back+Start shortcuts, extended controller flags, and held inputs during activation-rumble timer completion.
- Reject unsafe Wine/Proton XWayland bypass before top-level acceptance, cache safety behind X11 events, repair XCB child-query layout, and retire stale compositor overrides when falling back to XCB.
- Restore graphics as the automatic PyroWave queue preference; compute remains an explicit option.

## [v0.16.13] - 2026-10-01

### Fixed

- Include compositor work in PyroWave's frame pacing budget and use reusable Linux high-resolution packet timers, restoring the measured saturated composited 4K120 cadence without adding capture credits or frame queues.

### Added

- Add `[stream.video] log_stats` to enable or disable streaming diagnostic summaries and process sampling while preserving benchmark statistics and operational warnings.
- Implemented one-credit capture admission, direct-export rejection counters, GPU timing, import-cache telemetry, and async-compute selection with graphics fallback.

## [v0.16.12] - 2026-09-30

### Fixed

- Release completed direct-scanout buffers and flush Wayland release events before static-screen skipping, preventing swapchain image starvation under encoder load.

### Added

- Report scanout buffer releases and allocated swapchain image counts to diagnose capture stalls and image-count negotiation.

## [v0.16.11] - 2026-09-30

### Fixed

- Clear Tokio writable readiness after raw GSO sends encounter socket backpressure, preventing a retry loop from starving video transmission.
- Expire unused PyroWave DMA-BUF imports and release partial Vulkan import resources on setup errors.

### Added

- Five-second streaming diagnostics for capture resources, pipeline stages, transport backpressure, runtime delay, CPU usage, memory, and open file descriptors.

## [v0.16.10] - 2026-09-30

### Fixed

- Fix the 0.16.9 Vulkan query dispatch regression that crashed Steam's GPU process at Big Picture startup and forced software compositing, degrading streaming performance across encoders.
- Discover instance extensions through the Vulkan loader's global entry point so WSI initialization works when Mesa's device-selection layer is next in the chain.

## [v0.16.9] - 2026-09-30

### Fixed

- Negotiate driver-supported three-image swapchains on the XWayland Vulkan bypass using per-present-mode capabilities and swapchain maintenance, addressing conservative Wayland image-count limits.
- Gate WSI maintenance injection on real extension/feature support and restrict dynamic presentation to declared compatible modes.
- Refactor HDR and YUV 4:4:4 handleing

### Changed

- Deprecate and ignore `MOONSHINE_WSI_MIN_IMAGE_COUNT`; preserve ordinary driver image-count capabilities and report actual allocated swapchain counts.

## [v0.16.8] - 2026-09-30

### Added

- Preserve DualSense Edge identity and its four native extra buttons from compatible Moonlight clients through the virtual PlayStation controller.

### Changed

- Simplify the README and consolidate supporting guides under `docs/`.
- Document every `config.toml` setting and manual build, installation, and upgrade steps.
- Separate fork and upstream release history and require matching changelog notes before publishing releases.

## [v0.16.7] - 2026-09-30

### Fixed

- Capture the complete visible compositor scene, including cursors, overlays, and notifications, while keeping fullscreen direct export when safe.
- Preserve cursor visibility and correctly handle cursor replacement and destruction.
- Improve Steam overlay input routing and virtual controller family selection.

## [v0.16.6] - 2026-09-29

### Fixed

- Reconfigure video and audio on reconnect when codec, resolution, frame rate, HDR, or audio format changes.
- Resume unchanged streams through a fast path while restarting client-visible frame and packet epochs.

## [v0.16.5] - 2026-09-29

### Changed

- Pace UDP GSO transmission by frame size and bitrate and report pacing and send metrics.
- Preserve packetization across GSO chunk boundaries.

This tag points to a commit with embedded workspace version `0.16.4`.

## [v0.16.4] - 2026-09-29

### Added

- Configurable fixed, automatic, or disabled FEC with client feedback and bounds.
- PyroWave benchmark options and wire-byte/packet metrics.

### Fixed

- Respect minimum parity requirements and protocol limits when laying out FEC blocks.
- Rate-limit repeated FEC layout warnings and report PyroWave frames approaching size limits.

## [v0.16.3] - 2026-09-28

### Added

- Per-application `output_scale` for fractional Wayland output scaling.
- Public Pyroshine command, service, installer, and release package names.
- Release publishing from version tags, including portable and native packages.

### Changed

- Launch Plasma through a regular application entry and remove managed desktop-session handling.
- Improve PyroWave buffer handling and packetization efficiency and require hardware Vulkan devices.

### Fixed

- Improve compositor source-size selection and output geometry while preserving the client's physical stream resolution.

This release includes the branding, packaging, and compositor changes after the
commit referenced by v0.16.2, including the earlier legacy-tagged snapshots below.

## [v0.16.2] - 2026-09-28

### Added

- Native PyroWave encoding through the pinned C API, with separate codec/chroma/HDR negotiation and DMA-BUF interoperability checks.

This tag points to the initial PyroWave integration commit `fb5a89a`, earlier
than the v0.16.1.1 and v0.16.1.2 snapshots. Its embedded workspace version is
`0.16.1`; it does not contain all changes made by the later version-bump commit.

## [v0.16.1.2] - 2026-09-28

### Changed

- Remove redundant default initializers from application scanners.

Legacy four-component tag; embedded workspace version remains `0.16.1`.

## [v0.16.1.1] - 2026-09-28

### Added

- Initial fork integration of PyroWave, wire version 1 negotiation, hardware Vulkan checks, and encoding efficiency improvements.
- Pyroshine branding, install assets, and automatic release packaging.

### Changed

- Refactor desktop launching into normal application entries.

Legacy four-component tag; embedded workspace version remains `0.16.1`.
