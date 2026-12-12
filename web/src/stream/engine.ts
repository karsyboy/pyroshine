// The browser stream's engine: upstream Moonshine's stream.js, served from public/stream/ as it is
// (see that file), loaded at run time. This module only types and loads it.

import type { StreamToken } from "../api/types";

/** PyroWave is decoded with WebGPU, and only streamed when chosen. */
export type BrowserCodec = "hevc" | "h264" | "av1" | "pyrowave";

export interface StreamOptions {
  /** The application to launch; null resumes the running session. */
  applicationId: number | null;
  title: string;
  width: number;
  height: number;
  /** Stream at the window's size instead of width × height (the display's in full screen), and
   * reconnect at the new size when the stream enters or leaves full screen. */
  fit?: boolean;
  fps: number;
  bitrateKbps: number;
  audioChannels: number;
  hdr: boolean;
  /** Limit the codecs to this one; undefined lets Pyroshine choose, which never chooses PyroWave. */
  codec?: BrowserCodec;
  /** Full chroma (4:4:4), for PyroWave. */
  yuv444?: boolean;
  /** false: the captured mouse keeps this device's acceleration. */
  rawMouse: boolean;
  fullscreen: boolean;
  stats: boolean;
  controller: boolean;
  requestToken: () => Promise<StreamToken>;
  onClose: (message: string, failed: boolean) => void;
}

export interface StreamEngine {
  /** What this browser lacks for streaming, or null. */
  missingFeatures(): string | null;
  /** Why this browser cannot show HDR (of `codec`, if given), or null when it can. */
  hdrProblem(codec?: BrowserCodec): Promise<string | null>;
  /** The codecs this browser decodes, best first. */
  decodableCodecs(tenBit?: boolean): Promise<BrowserCodec[]>;
  CODEC_NAMES: Record<BrowserCodec, string>;
  /** Output channels of this device (2 when unknown). */
  speakerChannels(): number;
  /** Open a stream; call it in a user gesture (audio and full screen start there). */
  open(options: StreamOptions): unknown;
}

declare global {
  interface Window {
    MoonshineStream?: StreamEngine;
  }
}

let loading: Promise<StreamEngine> | null = null;

/** Load the engine and its stylesheet once. */
export function loadEngine(): Promise<StreamEngine> {
  loading ??= (async () => {
    const base = new URL("stream/", document.baseURI);
    if (!document.querySelector("link[data-stream-css]")) {
      const link = document.createElement("link");
      link.rel = "stylesheet";
      link.href = new URL("stream.css", base).href;
      link.dataset.streamCss = "";
      document.head.appendChild(link);
    }
    await import(/* @vite-ignore */ new URL("stream.js", base).href);
    if (!window.MoonshineStream) throw new Error("The stream engine did not load.");
    return window.MoonshineStream;
  })();
  loading.catch(() => {
    loading = null;
  });
  return loading;
}
