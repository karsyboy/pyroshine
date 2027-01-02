import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { TrueHdrStatus } from "../api/types";
import { TrueHdrCard, TrueHdrTerms } from "./TrueHdr";

const daemon = vi.hoisted(() => ({ true_hdr: null as TrueHdrStatus | null, notify: () => {} }));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon }));

const status: TrueHdrStatus = {
  state: "not_installed",
  reason: null,
  version: "0.2.1.0",
  download_bytes: 443_934_231,
  installed_bytes: 326_867_734,
  received_bytes: 0,
  in_use: false,
  custom_library: false,
  source: "pypi.nvidia.com",
  terms: [
    { title: "NVIDIA Software License Agreement", url: "https://www.nvidia.com/agreement/" },
    { title: "NVIDIA Open Model License", url: "https://www.nvidia.com/model/" },
  ],
};

const card = (change: Partial<TrueHdrStatus>) => {
  daemon.true_hdr = { ...status, ...change };
  return renderToStaticMarkup(<TrueHdrCard />).replace(/<style.*?<\/style>/g, "");
};
const buttons = (html: string) => [...html.matchAll(/<button([^>]*)>(.*?)<\/button>/g)].map(([, attributes, label]) => (/\sdisabled=/.test(attributes) ? `(${label})` : label));

describe("the card of the TrueHDR runtime", () => {
  it("has the buttons of each state", () => {
    expect(buttons(card({}))).toEqual(["Download"]);
    expect(buttons(card({ state: "unavailable", reason: "Not from NVIDIA." }))).toEqual([]);
    expect(buttons(card({ state: "downloading", received_bytes: 1e8 }))).toEqual(["Cancel"]);
    expect(buttons(card({ state: "unpacking" }))).toEqual(["Cancel"]);
    expect(buttons(card({ state: "installed" }))).toEqual(["Remove"]);
    expect(buttons(card({ state: "installed", in_use: true }))).toEqual(["(Remove)"]);
    expect(buttons(card({ state: "failed", reason: "NVIDIA's server answered 404." }))).toEqual(["Try again"]);
    expect(buttons(card({ custom_library: true }))).toEqual([]);
  });

  it("says why it is not there or not used", () => {
    expect(card({ state: "unavailable", reason: "Not from NVIDIA." })).toContain("Not from NVIDIA.");
    expect(card({ state: "failed", reason: "The server answered 404." })).toContain("The server answered 404.");
    expect(card({ state: "installed", reason: "Not from NVIDIA." })).toContain("It is not used: Not from NVIDIA.");
    expect(card({ custom_library: true })).toContain("MOONSHINE_TRUEHDR_LIBRARY");
  });

  it("names the source and links NVIDIA's terms, which are not accepted beforehand", () => {
    const terms = (accepted: boolean) => renderToStaticMarkup(<TrueHdrTerms status={status} accepted={accepted} onAccept={() => {}} />);
    expect(terms(false)).toContain("444 MB");
    expect(terms(false)).toContain("pypi.nvidia.com");
    for (const { title, url } of status.terms) {
      expect(terms(false)).toContain(`href="${url}"`);
      expect(terms(false)).toContain(title);
    }
    expect(terms(false)).not.toMatch(/<input[^>]*\schecked/);
    expect(terms(true)).toMatch(/<input[^>]*\schecked/);
  });
});
