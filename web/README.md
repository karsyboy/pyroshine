# Pyroshine web interface

The management interface for a running Pyroshine server: sign-in, pairing,
the stream on Home, Play in the browser, paired clients, profiles, applications,
settings (with updates and maintenance) and logs (diagnostics and session
history). User documentation is in
[Web interface and tray](../docs/MANAGEMENT.md); the design is described in
[Architecture](../docs/ARCHITECTURE.md#management).

It is a React, TypeScript and Material UI application that the server serves
as static files (`share/pyroshine/web`). It talks only to the server's HTTP API
(`/api/v1/`) and its event stream; Node.js is needed to build it, never at
runtime. The desktop tray (`../src/tray`) only opens these pages.

| Part | Where |
| --- | --- |
| Pages and components | `src/pages/`, `src/components/` |
| API contract | `src/api/backend.ts` (typed operations and stream events) |
| Server client | `src/api/http.ts` (JSON with the session cookie and CSRF token; Server-Sent Events) |
| Sign-in and live state | `src/state/auth.tsx`, `src/state/daemon.tsx` |
| Profiles | `src/pages/Profiles.tsx`, `src/components/ProfileDialog.tsx`, `src/components/ProfileDevices.tsx` (their devices), `src/components/IconPicker.tsx` (their icons, which come from the server), `src/components/DesktopDevices.tsx` (who sees Desktop Mode, also in Settings), `src/state/profiles.ts` (names, sizes, what a change of devices means and sends); what a profile is: [Profiles](../docs/PROFILES.md) |
| Settings page | `src/pages/Settings.tsx`, `src/config/sections.ts` (menu, search and which settings apply), from the server's schema |
| Download of NVIDIA's TrueHDR runtime | `src/components/TrueHdr.tsx` (a card in Settings → Video), `src/state/trueHdr.ts` (what it shows and offers in each state) |
| Routes | `src/state/route.ts` (hash routes the tray and notifications open) |

## Build

Prerequisites: Node.js 20 or newer with npm.

```sh
cd web
npm ci
npm run build
```

The output is `dist/`; packages install it as `/usr/share/pyroshine/web`. To run
a locally built server against it, set the environment variable
`MOONSHINE_WEB_ROOT` to the `dist/` directory. The build writes
`dist/pyroshine-web.json` with the version from `package.json`; the server
warns when it differs from its own.

The last step of the build (`scripts/compress.mjs`) stores the scripts and
style sheets as gzip, for example `assets/index-….js.gz`. The server sends such
a file under its own name, and unpacks it for a browser that does not accept
gzip. Other web servers do not do that, so `dist/` is made for Pyroshine only.

The interface is versioned with the server. Do not edit the versions in
`package.json` or `package-lock.json` by hand: `python3 scripts/changelog.py
sync-versions` (also run by the release's `prepare`) copies the workspace
version into them, and CI's changelog check fails while they differ.

## Develop

```sh
npm run dev   # http://localhost:1420
```

The dev server proxies `/api` to a running Pyroshine at
`http://127.0.0.1:47990` (`PYROSHINE_URL` selects another), so the page is
developed against real state with hot reload; sign in as usual.

## Checks

```sh
npm run typecheck
npm test
npm run build
```

The settings editor renders forms from the server's configuration schema.
`src/api/schema.fixture.json` is a copy of that schema used by the tests; a server test fails when it is out of date. Regenerate it with:

```sh
MOONSHINE_UPDATE_UI_FIXTURES=1 cargo test -p moonshine-core ui_schema_fixture_is_current
```

`src/api/profiles.fixture.json` is a document as the server sends it; a server test checks that.

Icons derive from `assets/logo-no-text.png`; regenerate them with
`python3 web/scripts/generate-icons.py` (requires Pillow).

## Acceptance checks

Automated tests cover the HTTP API and its protections over a real listener,
the management interface over a private bus, sign-in and sessions, the session
history store, update checks, the session-phase derivation, pairing token
binding, configuration editing, the tray's routing and session detection, and
the frontend's client, routes, draft logic and library page. These checks need
a host with a GPU, a browser and a Moonlight client; record the browsers,
desktop environment and client used.

1. **First run (headless).** On a host without a desktop session, start the
   service and run `pyroshine web setup` over SSH. Through `ssh -L
   47990:127.0.0.1:47990`, open the page on another computer, enter the code
   and a password: **Home** appears. Without signing in, every page and
   `/api/v1/overview` refuse access; another local user's `curl` gets 401.
2. **Pairing.** Pair a Moonlight client from **Clients**: the request appears
   live, entering its PIN pairs it and it is listed; a wrong PIN fails on both
   sides; **Reject** ends the request; restarting pairing in Moonlight replaces
   the shown request. Revoke the client: it can no longer connect.
3. **Streaming state.** Start a stream: **Home** matches the application,
   mode, codec, HDR and audio Moonlight negotiated, with statistics about once
   per second. Disconnect and resume Moonlight: "Client disconnected", then
   streaming again. **End Session** returns to idle through the normal teardown.
   The session appears in **Logs → Session history** with its reconnect and stop.
4. **Settings.** Search finds a setting of another section. The side tabs
   open each section, and on a phone the list of sections does. Edit a commented `config.toml` and save: only the edited
   settings change, invalid values are refused, an external edit before saving
   reports a conflict, and the restart notice appears. **Restart now** (confirm)
   shows the restarting notice, the page reconnects, the notice is gone and the
   saved setting is in effect; the process ID is unchanged and the tray returns.
5. **Resilience.** With a stream running, close the browser, reload the page
   and open a second tab: the stream is unaffected and both tabs follow it.
   Restart the service: the page shows it is reconnecting and recovers on its
   own, still signed in. Sign out in one tab: the other returns to sign-in.
6. **Desktop tray (KDE Plasma Wayland).** Log in: exactly one tray icon appears
   (plain logo). Left-click opens **Home** in the default browser, focused.
   A pairing request turns the icon indigo and shows one notification (a
   retrying client updates it); clicking it opens that request. Streaming shows
   the green badge, a disconnected client the amber one; **End Session** works
   without a browser. **Hide Tray Icon** and `kill -9` of the tray leave the
   server and stream running; after `kill -9` the service starts the tray again
   within seconds with the current state. Log out and in: the icon follows the
   session. On a host without a desktop, no tray process starts.
7. **Browsers.** Repeat 1–5 briefly in Firefox and a Chromium-based browser, and
   check the layout on a phone-sized window (navigation at the bottom, no sideways
   scrolling). On a real phone, add the page to the home screen, stream, and try
   the **⋯** menu, typing, the on-screen controller, Back, and locking the phone
   for a minute.
8. **Applications.** With a Steam scanner, install or uninstall a small game:
   within about 15 seconds it appears in or leaves **Applications** and the
   client's list. Hide a game; restart: it stays hidden with the same ID.
9. **Profiles.** Create one: the **Main profile** appears with every client. Select **Choose devices**
   on the new card and tick a client: the page says that the client loses the Main profile. Save, and the
   client lists only what the profile has. Start Steam from it: the card says **On**, **Home** names the
   profile, and **Reset** and **Delete** are off. After the session its size appears. Reset it, then delete
   it: each says first what goes, and the delete that the client gets the Main profile again. Turn a client off
   under **Devices that see Desktop Mode**: Desktop Mode leaves its list.
