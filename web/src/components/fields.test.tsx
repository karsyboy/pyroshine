import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { FieldSpec } from "../api/types";
import { FieldControl } from "./fields";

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

describe("folder list that Pyroshine can fill in", () => {
  const spec: FieldSpec = { ...env, path: "folders", label: "Shared games", kind: { type: "path_list", expands: true, automatic: true } };
  const folders = (value: unknown) => renderToStaticMarkup(<FieldControl spec={spec} value={value} onChange={() => {}} />);

  it("shows folders only when they are chosen", () => {
    expect(folders("auto")).toContain("Automatic");
    expect(folders("auto")).not.toContain('aria-label="Directory 1"');
    expect(folders(["/games"])).toContain('value="/games"');
    expect(folders([])).toContain('aria-label="Directory 1"');
  });
});
