import type { TransportDetails } from "../api/types";

const mbps = (value: number) => (value >= 1000 ? `${+(value / 1000).toFixed(1)} Gb/s` : `${value} Mb/s`);

/** The stream's parity policy, for example "Automatic: starts at 0 %, between 0 and 20 %". */
export function fecPolicy(transport: TransportDetails): string {
  switch (transport.fec_mode) {
    case "off":
      return "Off";
    case "fixed":
      return `Fixed at ${transport.fec_percentage} %`;
    case "auto":
      return `Automatic: starts at ${transport.fec_percentage} %, between ${transport.fec_min_percentage} and ${transport.fec_max_percentage} %`;
    default:
      return transport.fec_mode;
  }
}

/** How PyroWave frames are paced, with the known link speeds; null for other codecs. */
export function pacingDescription(transport: TransportDetails): string | null {
  if (!transport.pacing) return null;
  const links = [
    transport.host_link_mbps ? `host ${mbps(transport.host_link_mbps)}` : null,
    transport.client_link_mbps ? `client ${mbps(transport.client_link_mbps)}` : null,
  ].filter(Boolean);
  const known = links.length ? ` (${links.join(", ")})` : "";
  const unreported = transport.client_link_mbps ? "" : "; the client reported no wired link (Wi-Fi or an older client)";
  if (transport.pacing === "measured") return `At the pace that the client's network test found${known}`;
  return transport.pacing === "link"
    ? `At the wired link's burst share${known}${unreported}`
    : `Spread across each frame's bitrate window${known}${unreported}`;
}
