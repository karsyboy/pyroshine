import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { UpdateStatus } from "../api/types";
import { SettingsHub } from "./SettingsHub";
import { UpdatesPage } from "./Updates";

const daemon = vi.hoisted(() => ({ update: null as UpdateStatus | null, notify: () => {} }));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon }));

const status: UpdateStatus = {
  current_version: "0.27.0",
  automatic: false,
  channel: "stable",
  checking: false,
  last_checked_ms: null,
  last_error: null,
  latest: { version: "0.27.1", prerelease: false, published_at: null, url: "https://example.com/v0.27.1" },
  update_available: true,
  dismissed: false,
  install: {
    kind: "ostree",
    label: "Fedora Atomic package",
    steps: ["Replace the layered package: sudo rpm-ostree uninstall pyroshine --install ./pyroshine.rpm"],
  },
};

function text(update: UpdateStatus, page = <UpdatesPage />) {
  daemon.update = update;
  return renderToStaticMarkup(page).replace(/<style.*?<\/style>|<[^>]+>/g, "");
}

describe("updates page", () => {
  it("shows the server's steps for this installation", () => {
    const shown = text(status);
    expect(shown).toContain("Pyroshine 0.27.1 is available");
    expect(shown).toContain("Fedora Atomic package");
    expect(shown).toContain("sudo rpm-ostree uninstall pyroshine");
  });

  it("calls only the newest release the newest", () => {
    const current = { ...status, update_available: false };
    const latest = { ...status.latest!, version: "0.27.0" };
    expect(text({ ...current, latest })).toContain("Pyroshine 0.27.0 is the newest stable release.");
    expect(text({ ...current, latest, channel: "prerelease" })).toContain("Pyroshine 0.27.0 is the newest release.");

    const prerelease = text({ ...current, current_version: "0.28.0-prerelease.2", latest });
    expect(prerelease).toContain("Pyroshine 0.28.0-prerelease.2 is newer than the newest stable release, 0.27.0.");
    expect(prerelease).not.toContain("is the newest");
  });

  it("has a badge on its tab until the update is dismissed", () => {
    const hub = <SettingsHub params={new URLSearchParams("tab=updates")} navigate={() => {}} />;
    expect(text(status, hub)).toContain("Updates1");
    expect(text({ ...status, dismissed: true }, hub)).not.toContain("Updates1");
  });
});
