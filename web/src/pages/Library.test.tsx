import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { LibraryApplication, LibrarySnapshot, LibrarySource } from "../api/types";
import { libraryOverrideKeys } from "../state/applications";
import { LibraryContent, LibraryPage, PAGE_SIZE, filterApplications, rowKeys } from "./Library";

const library = vi.hoisted(() => ({
  state: {
    snapshot: null as LibrarySnapshot | null,
    error: null as { kind: string; message: string } | null,
    reload: async () => {},
  },
}));
vi.mock("../state/daemon", () => ({ useDaemon: () => ({ connected: true, notify: () => {} }), useNow: () => 1_000_000 }));
vi.mock("../state/library", () => ({ useLibrary: () => library.state }));

const app = (overrides: Partial<LibraryApplication>): LibraryApplication => ({
  key: "steam:620",
  id: 620,
  title: "Portal 2",
  source: "steam",
  source_label: "Steam",
  manual: false,
  scanner: 0,
  native_id: "620",
  state: "available",
  offered: true,
  state_detail: null,
  can_hide: true,
  artwork: "steam",
  command: ["steam"],
  ...overrides,
});

const source = (overrides: Partial<LibrarySource> = {}): LibrarySource => ({
  scanner: 0,
  kind: "steam",
  label: "Steam",
  root: "$HOME/.local/share/Steam",
  status: "ok",
  message: null,
  hint: null,
  applications: 3,
  stale_applications: 0,
  last_scan_ms: 1_000_000 - 30_000,
  duration_ms: 12,
  watched: true,
  ...overrides,
});

const applications = [
  app({ key: "manual:0", id: 1, title: "Steam", source: "manual", source_label: "Manual", manual: true, scanner: null, native_id: null, can_hide: false }),
  app({}),
  app({ key: "steam:400", id: 400, title: "Portal", native_id: "400", state: "hidden", offered: false }),
  app({ key: "heroic:legendary/Min", id: 9, title: "Hades (Heroic)", source: "heroic", source_label: "Heroic", native_id: "legendary/Min" }),
  app({ key: "desktop:portal.desktop", id: 0, title: "Portal 2", source: "desktop", source_label: "Desktop entries", native_id: "portal.desktop", state: "duplicate", offered: false, can_hide: false, artwork: null }),
];

const snapshot = (overrides: Partial<LibrarySnapshot> = {}): LibrarySnapshot => ({
  generation: 3,
  scanning: false,
  auto_refresh: true,
  poll_interval_secs: 300,
  last_refresh_ms: 1_000_000 - 30_000,
  notice: null,
  sources: [source()],
  applications,
  ...overrides,
});

const render = (value: LibrarySnapshot) =>
  renderToStaticMarkup(<LibraryContent snapshot={value} navigate={() => {}} onRescan={() => {}} onToggle={() => {}} />);

describe("filtering", () => {
  const titles = (filter: Parameters<typeof filterApplications>[1]) => filterApplications(applications, filter).map((a) => a.key);

  it("searches titles, launchers, launcher IDs and Moonlight IDs", () => {
    expect(titles({ query: "portal", view: "all", source: "all" })).toEqual(["steam:620", "steam:400", "desktop:portal.desktop"]);
    expect(titles({ query: "HEROIC", view: "all", source: "all" })).toEqual(["heroic:legendary/Min"]);
    expect(titles({ query: "400", view: "all", source: "all" })).toEqual(["steam:400"]);
    expect(titles({ query: "legendary", view: "all", source: "all" })).toEqual(["heroic:legendary/Min"]);
  });

  it("filters by visibility and source", () => {
    expect(titles({ query: "", view: "offered", source: "all" })).toEqual(["manual:0", "steam:620", "heroic:legendary/Min"]);
    expect(titles({ query: "", view: "hidden", source: "all" })).toEqual(["steam:400"]);
    expect(titles({ query: "", view: "not_offered", source: "all" })).toEqual(["steam:400", "desktop:portal.desktop"]);
    expect(titles({ query: "", view: "all", source: "manual" })).toEqual(["manual:0"]);
  });
});

describe("row keys", () => {
  it("stay unique when the server lists one key twice, and the same under any filter", () => {
    const first = app({ key: "steam:2694490", title: "Path of Exile 2" });
    const duplicate = app({ key: "steam:2694490", title: "Path of Exile 2", state: "duplicate", offered: false });
    const faugus = app({ key: "faugus:battlenet", title: "Battle.net", source: "faugus", source_label: "Faugus Launcher" });
    const keys = rowKeys([first, duplicate, faugus]);
    expect([keys.get(first), keys.get(duplicate), keys.get(faugus)]).toEqual(["steam:2694490", "steam:2694490#1", "faugus:battlenet"]);
    expect(new Set(keys.values()).size).toBe(3);
  });
});

describe("library page", () => {
  it("tells manual and discovered applications apart and offers visibility controls for discovered ones", () => {
    const html = render(snapshot());
    expect(html).toContain("3 offered to clients · 1 hidden · updated 30 s ago");
    expect(html).toContain("Manual");
    // Manual entries are edited in Settings; discovered ones get a switch.
    expect(html).toContain("Edit");
    expect(html).toContain('aria-label="Offer Portal 2 to clients"');
    expect(html).not.toContain('aria-label="Offer Steam to clients"');
    expect(html).toContain("Duplicate");
    expect(html).toContain("Hidden");
    expect(html).toContain("Rescan");
  });

  it("marks every manual controller and frame limit override even after the list is reordered", () => {
    const manual = { title: "Steam", command: ["steam"], host_gamepads: false };
    const catalog = [applications[0]];
    const renderManual = (settings: Record<string, unknown>) => renderToStaticMarkup(
      <LibraryContent snapshot={snapshot({ applications: catalog })} onRescan={() => {}} onToggle={() => {}}
        overrideKeys={libraryOverrideKeys(catalog, [{ title: "Other" }, { ...manual, ...settings }], [])} />
    );
    const settings = {
      gamepad_emulation: "auto", gamepad_xbox_fallback: "xbox_elite", gamepad_playstation_fallback: "dualshock4",
      gamepad_motion_profile: "off", touchpad_mode: "native", touchpad_options_switch: "disabled",
      touchpad_sensitivity: 100, touchpad_scroll: "off", touchpad_press: "on", touchpad_tap: "off",
      touchpad_two_finger: "on", touchpad_corner: "off", frame_limit_mode: "off", frame_limit_method: "proton",
      frame_limit_fps: 60, stream_max_bitrate_kbps: 20000, stream_max_size: "1920x1080", stream_max_fps: 60, stream_sdr_only: true,
    };
    for (const [path, value] of Object.entries(settings)) {
      expect(renderManual({ [path]: value }), path).toContain("Overrides");
    }
    expect(renderManual({ touchpad_mode: null, frame_limit_mode: "", stream_sdr_only: false })).not.toContain("Overrides");
    expect(renderManual({})).not.toContain("Overrides");
  });

  it("orders badges before Edit and renders changes from saved settings and visibility", () => {
    const manual = applications[0];
    const game = applications[1];
    const renderRows = (hidden: boolean, enabled: boolean) => {
      const catalog = [manual, { ...game, state: hidden ? "hidden" as const : "available" as const, offered: !hidden }];
      const manualItem = enabled ? { title: manual.title, frame_limit_fps: 60 } : { title: manual.title };
      const override = enabled ? { key: game.key, host_gamepads: false } : { key: game.key };
      const html = renderToStaticMarkup(<LibraryContent snapshot={snapshot({ applications: catalog })}
        onRescan={() => {}} onToggle={() => {}} onOverride={() => {}}
        overrideKeys={libraryOverrideKeys(catalog, [manualItem], [override])} />);
      return html.split(/data-key="(?:manual:0|steam:620)"/).slice(1);
    };
    const [manualRow, hiddenRow] = renderRows(true, true);
    expect(manualRow).toMatch(/>Overrides<.*>Manual<.*>Edit</);
    expect(hiddenRow).toMatch(/>Overrides<.*>Hidden<.*>Edit</);
    const [clearedManual, visibleRow] = renderRows(false, false);
    expect(clearedManual).toMatch(/>Manual<.*>Edit</);
    expect(clearedManual).not.toContain(">Overrides<");
    expect(visibleRow).not.toMatch(/>(Overrides|Hidden)</);
  });

  it("offers discovered override editing without replacing visibility controls", () => {
    const html = renderToStaticMarkup(<LibraryContent snapshot={snapshot()} onRescan={() => {}} onToggle={() => {}}
      onOverride={() => {}} overrideKeys={new Set(["steam:620"])} />);
    expect(html).toContain("Overrides");
    expect(html).toContain('aria-label="Offer Portal 2 to clients"');
    expect(html).toContain('aria-label="Offer Portal to clients"');
    const duplicate = html.split('data-key="desktop:portal.desktop"')[1];
    expect(duplicate).not.toContain('>Edit<');
  });

  it("shows scan progress and actionable source errors", () => {
    const html = render(
      snapshot({
        scanning: true,
        sources: [
          source({
            status: "partial",
            message: "Steam library /mnt/games is not accessible",
            hint: "Mount the drive or fix its permissions, then rescan.",
            stale_applications: 2,
            watched: false,
          }),
        ],
      }),
    );
    expect(html).toContain("Scanning…");
    expect(html).toContain("Partly unavailable");
    expect(html).toContain("Steam library /mnt/games is not accessible");
    expect(html).toContain("Mount the drive or fix its permissions, then rescan.");
    expect(html).toContain("(2 from the last good scan)");
    expect(html).toContain("Periodic checks");
  });

  it("explains disabled automatic updates and missing scanners", () => {
    const html = render(snapshot({ auto_refresh: false, sources: [] }));
    expect(html).toContain("Automatic updates are off");
    expect(html).toContain("No game launchers added");
  });

  it("renders large libraries a page at a time", () => {
    const many = Array.from({ length: PAGE_SIZE * 3 }, (_, index) => app({ key: `steam:${index}`, id: index + 1, title: `Game ${index}` }));
    const html = render(snapshot({ applications: many }));
    expect(html.match(/role="listitem"/g)?.length).toBe(PAGE_SIZE);
    expect(html).toContain(`Showing ${PAGE_SIZE} of ${PAGE_SIZE * 3}`);
  });

  it("explains a daemon without a library", () => {
    library.state = { ...library.state, snapshot: null, error: { kind: "incompatible", message: "Unknown method" } };
    expect(renderToStaticMarkup(<LibraryPage navigate={() => {}} />)).toContain("support the game library");
    library.state = { ...library.state, snapshot: snapshot(), error: null };
    expect(renderToStaticMarkup(<LibraryPage navigate={() => {}} />)).toContain("offered to clients");
  });
});

describe("artwork", () => {
  it("shows each entry's box art and a placeholder without one", () => {
    const html = render(snapshot());
    expect(html).toContain('src="/api/v1/library/artwork?key=steam%3A620&amp;v=3"');
    expect(html).toContain('loading="lazy"');
    expect(html).toContain("No box art");
    expect(html).not.toContain("key=desktop%3Aportal.desktop");
  });
});
