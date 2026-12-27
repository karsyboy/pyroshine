import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import schemaJson from "../api/schema.fixture.json";
import type { ConfigSchema, ConsolesSnapshot, FieldSpec } from "../api/types";
import { FieldControl } from "./fields";

const daemon = vi.hoisted(() => ({ consoles: null as ConsolesSnapshot | null }));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon }));

/// Every place in the server's schema where an entry names its console.
const specs: FieldSpec[] = [];
const collect = (value: unknown) => {
  if (Array.isArray(value)) value.forEach(collect);
  else if (value && typeof value === "object") {
    if ("path" in value && value.path === "console") specs.push(value as FieldSpec);
    Object.values(value).forEach(collect);
  }
};
collect(schemaJson.schema as ConfigSchema);

const render = (value: string | null, spec = specs[0], consoles: ConsolesSnapshot | null = fixtureJson as ConsolesSnapshot) => {
  daemon.consoles = consoles;
  return renderToStaticMarkup(<FieldControl spec={spec} value={value} onChange={() => {}} />);
};
const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "");

describe("console of an application or launcher", () => {
  it("is a choice wherever the settings have one", () => {
    // Applications, overrides and every kind of launcher.
    expect(specs.length).toBeGreaterThan(2);
    for (const spec of specs) {
      const html = render("alex", spec);
      expect(html).toContain('role="combobox"');
      expect(text(html)).toContain("Alex");
      expect(html).toContain('value="alex"');
    }
  });

  it("may be none, except where the entry says that it has one", () => {
    expect(text(render(null))).toContain("None");
    const set = { ...specs[0], kind: { ...specs[0].kind, optional: false } } as FieldSpec;
    expect(text(render(null, set))).toContain("Choose a console");
  });

  it("keeps an id that has no console yet", () => {
    const html = render("kids");
    expect(html).toContain('value="kids"');
    expect(text(html)).toContain("kids (new)");
    expect(text(html)).toContain("The first start makes it.");
    expect(text(render("alex"))).not.toContain("first start");
  });

  it("says where consoles are made while there are none", () => {
    expect(text(render(null, specs[0], null))).toContain("Make one on the Consoles page.");
    expect(text(render("kids", specs[0], null))).toContain("kids (new)");
  });
});
