// What the card for NVIDIA's TrueHDR runtime shows and offers (`components/TrueHdr.tsx`).

import type { TrueHdrState, TrueHdrStatus } from "../api/types";

/// What the settings search finds the card by.
export const TRUE_HDR = {
  label: "NVIDIA TrueHDR runtime",
  help: "Optional download for Auto HDR on NVIDIA graphics cards.",
};

export interface TrueHdrView {
  label: string;
  /// Of a download: `null` while its length says nothing. Undefined when nothing runs.
  percent?: number | null;
  detail: string;
  canDownload: boolean;
  canCancel: boolean;
  canRemove: boolean;
}

const LABELS: Record<TrueHdrState, string> = {
  unavailable: "Not available on this PC",
  not_installed: "Not installed",
  downloading: "Downloading",
  unpacking: "Installing",
  installed: "Installed",
  failed: "Not installed",
};

/// In decimal megabytes, as download pages and disks count.
export function megabytes(count: number): string {
  return `${Math.round(count / 1_000_000)} MB`;
}

export function trueHdrView(status: TrueHdrStatus): TrueHdrView {
  const { state, download_bytes: total } = status;
  const view: TrueHdrView = {
    label: LABELS[state],
    detail: "",
    // A download would not be used beside the administrator's own library.
    canDownload: (state === "not_installed" || state === "failed") && !status.custom_library,
    canCancel: state === "downloading" || state === "unpacking",
    canRemove: state === "installed" && !status.in_use,
  };
  switch (state) {
    case "unavailable":
      view.detail = status.reason ?? "";
      break;
    case "not_installed":
    case "failed":
      view.detail = `Version ${status.version}. The download from ${status.source} is ${megabytes(total)}, and it takes ${megabytes(status.installed_bytes)} on the disk.`;
      break;
    case "downloading": {
      // Never complete before the server has checked the file.
      const percent = total > 0 ? Math.min(99, Math.floor((100 * status.received_bytes) / total)) : 0;
      view.percent = percent;
      view.detail = `${megabytes(status.received_bytes)} of ${megabytes(total)} (${percent} %) from ${status.source}`;
      break;
    }
    case "unpacking":
      view.percent = null;
      view.detail = "Checking and unpacking the files";
      break;
    case "installed":
      view.detail = `Version ${status.version}, ${megabytes(status.installed_bytes)} on the disk.`;
      if (!status.custom_library && !status.reason) {
        view.detail += status.in_use
          ? " A stream has loaded it since Pyroshine started. To remove it, restart Pyroshine first."
          : " Auto HDR uses it from the next stream on, unless its backend is set to Vulkan ITM.";
      }
      break;
  }
  return view;
}
