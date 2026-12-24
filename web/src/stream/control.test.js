import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ExtensionControl } from "../../public/stream/control.js";

const CONTROL = 7;
const CURSOR_REQUEST = 0x5540;
const CURSOR_SHAPE = 0x5541;
const CLIPBOARD = 0x5508;

/** A message of the server: type, length, body. */
function packet(type, body) {
  const bytes = new Uint8Array(4 + body.length);
  const view = new DataView(bytes.buffer);
  view.setUint16(0, type, true);
  view.setUint16(2, body.length, true);
  bytes.set(body, 4);
  return bytes;
}

describe("the browser stream's pointer and clipboard", () => {
  let sent, view, clipboard, query, control;
  const messages = (type) =>
    sent.filter((payload) => new DataView(payload.buffer).getUint16(0, true) === type).map((payload) => payload.slice(2));

  beforeEach(() => {
    sent = [];
    view = { style: { cursor: "" } };
    clipboard = { readText: vi.fn(async () => "from this device"), writeText: vi.fn(async () => {}) };
    query = vi.fn(async () => ({ state: "granted" }));
    vi.stubGlobal("navigator", { clipboard, permissions: { query }, maxTouchPoints: 0 });
    vi.stubGlobal("window", {});
    vi.stubGlobal("document", { hasFocus: () => true, pointerLockElement: null });
    control = new ExtensionControl(
      { view, on: () => {}, send: (kind, payload) => kind === CONTROL && sent.push(payload) },
      CONTROL,
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  it("asks for the pointer again with every start", () => {
    expect(sent).toEqual([]);
    control.start();
    control.start();
    const asked = messages(CURSOR_REQUEST);
    expect(asked).toHaveLength(2);
    expect([...asked[0].slice(0, 2)]).toEqual([1, 1]);
  });

  it("shows the host's pointer", () => {
    control.start();
    expect(control.onFeedback(packet(CURSOR_SHAPE, new Uint8Array([1, 0, 0, 0, 0, 0, 0, 0])))).toBe(true);
    expect(view.style.cursor).toBe("none");
    control.onFeedback(packet(CURSOR_SHAPE, new Uint8Array([1, 1, 0, 0, 0, 0, 0, 0])));
    expect(view.style.cursor).toBe("default");
    // Rumble is not one of these messages.
    expect(control.onFeedback(packet(0x010b, new Uint8Array(10)))).toBe(false);
  });

  it("shares the clipboard both ways and does not send the host's text back", async () => {
    control.start();
    await vi.waitFor(() => expect(messages(CLIPBOARD)).toHaveLength(2));
    const text = messages(CLIPBOARD)[1];
    expect(new TextDecoder().decode(text.slice(10))).toBe("from this device");

    const copied = new TextEncoder().encode("from the PC");
    const frame = new Uint8Array(10 + copied.length);
    frame.set([1, 1, 9, 9, 9, 9, copied.length]);
    frame.set(copied, 10);
    control.onFeedback(packet(CLIPBOARD, frame));
    expect(clipboard.writeText).toHaveBeenCalledWith("from the PC");
    clipboard.readText.mockResolvedValue("from the PC");
    await control.readClipboard();
    expect(messages(CLIPBOARD)).toHaveLength(2);
  });

  it("leaves the clipboard alone in a browser without the permission", async () => {
    query.mockRejectedValue(new TypeError());
    control.start();
    await control.readClipboard();
    expect(clipboard.readText).not.toHaveBeenCalled();
  });
});
