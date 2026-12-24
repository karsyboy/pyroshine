import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { FieldSpec } from "../api/types";
import { FieldControl } from "./fields";

const phone = "ab".repeat(32);
vi.mock("../state/daemon", () => ({
  useDaemon: () => ({ clients: { clients: [{ fingerprint: "ab".repeat(32), label: "Phone" }], legacy_client_ids: [] } }),
}));

const env: FieldSpec = {
  path: "env",
  section: "applications",
  label: "Environment",
  help: "Extra environment variables.",
  kind: { type: "environment" },
  heading: null,
  applies_when: [],
  advanced: true,
  caution: null,
  required: false,
};

const render = (value: unknown) => renderToStaticMarkup(<FieldControl spec={env} value={value} onChange={() => {}} />);

describe("shared folders", () => {
  const spec: FieldSpec = { ...env, path: "files.shared_folder", section: "files", label: "Shared folders", kind: { type: "shared_folder_list" } };
  const folders = (value: unknown) => renderToStaticMarkup(<FieldControl spec={spec} value={value} onChange={() => {}} />);

  it("names the devices that see a folder", () => {
    const html = folders([{ name: "Music", path: "~/Music", write: true, devices: [phone.toUpperCase()] }]);
    expect(html).toContain('value="Music"');
    expect(html).toContain('value="~/Music"');
    expect(html).toContain("Phone");
    expect(html).toMatch(/type="checkbox"[^>]*checked/);
  });

  it("says that a folder without devices is for all, and keeps a device that is gone", () => {
    expect(folders([{ name: "Music", path: "/m" }])).toContain("Every device that may take files");
    expect(folders([{ name: "Music", path: "/m", devices: ["cd".repeat(32)] }])).toContain("Unknown device");
    expect(folders([])).toContain("Share a folder");
  });
});

describe("environment field", () => {
  it("shows one row per variable", () => {
    const html = render({ COSMIC_BACKEND: "winit", DXVK_HUD: "fps" });
    expect(html).toContain('value="COSMIC_BACKEND"');
    expect(html).toContain('value="winit"');
    expect(html).toContain('value="DXVK_HUD"');
    expect(html).toContain("Add variable");
  });

  it("offers an empty row when unset", () => {
    const html = render(null);
    expect(html).toContain('aria-label="Variable 1 name"');
    expect(html).not.toContain('aria-label="Variable 2 name"');
  });

  it("flags names systemd would reject", () => {
    expect(render({ "1BAD": "x" })).toContain("Letters, digits and _");
    expect(render({ GOOD_1: "x" })).not.toContain("Letters, digits and _");
  });
});
