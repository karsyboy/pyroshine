import { describe, expect, it } from "vitest";
import type { TrueHdrStatus } from "../api/types";
import { trueHdrView } from "./trueHdr";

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
  terms: [{ title: "NVIDIA Software License Agreement", url: "https://www.nvidia.com/agreement/" }],
};

describe("the card of the TrueHDR runtime", () => {
  it("says what a download costs, and offers it only where it is of use", () => {
    const view = trueHdrView(status);
    expect(view.detail).toContain("444 MB");
    expect(view.detail).toContain("327 MB on the disk");
    expect(view.canDownload).toBe(true);
    expect(trueHdrView({ ...status, state: "failed", reason: "NVIDIA's server answered 404." }).canDownload).toBe(true);
    expect(trueHdrView({ ...status, custom_library: true }).canDownload).toBe(false);

    const unavailable = trueHdrView({ ...status, state: "unavailable", reason: "Not from NVIDIA." });
    expect(unavailable).toMatchObject({ detail: "Not from NVIDIA.", canDownload: false, canCancel: false, canRemove: false });
  });

  it("follows a download, which is complete only once the server has checked it", () => {
    const at = (received_bytes: number) => trueHdrView({ ...status, state: "downloading", received_bytes });
    expect(at(0)).toMatchObject({ percent: 0, canCancel: true, canDownload: false });
    expect(at(120_000_000)).toMatchObject({ percent: 27, detail: "120 MB of 444 MB (27 %) from pypi.nvidia.com" });
    expect(at(status.download_bytes).percent).toBe(99);
    expect(trueHdrView({ ...status, state: "unpacking" })).toMatchObject({ percent: null, canCancel: true });
    expect(trueHdrView(status).percent).toBeUndefined();
  });

  it("offers to remove it only while the server has not loaded it", () => {
    const installed: TrueHdrStatus = { ...status, state: "installed" };
    expect(trueHdrView(installed)).toMatchObject({ canRemove: true, canDownload: false });
    expect(trueHdrView(installed).detail).toContain("from the next stream on");
    const inUse = trueHdrView({ ...installed, in_use: true });
    expect(inUse.canRemove).toBe(false);
    expect(inUse.detail).toContain("restart Pyroshine first");
    expect(trueHdrView({ ...installed, reason: "Not from NVIDIA." }).detail).not.toContain("next stream");
  });
});
