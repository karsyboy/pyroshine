import { describe, expect, it } from "vitest";
import { gamepadMetadata, mappedButton } from "../../public/stream/stream-gamepad.js";

const pad = (id, count = 18) => ({ id, buttons: Array(count).fill({ pressed: false }) });

describe("browser controller announcements", () => {
  it.each(["054c-0df2-Wireless Controller", "Wireless Controller (Vendor: 054C Product: 0DF2)"])(
    "recognizes the Edge subtype for %s", (id) => {
      expect(gamepadMetadata(pad(id))).toEqual({ kind: 2, capabilities: 0x201, supportedButtons: 0x10f7ff });
    },
  );

  it("does not infer an Edge from a name or an extra button", () => {
    expect(gamepadMetadata(pad("DualSense Edge", 17))).toEqual({ kind: 2, capabilities: 1, supportedButtons: 0xf7ff });
    expect(gamepadMetadata(pad("Wireless Controller"))).toEqual({ kind: 0, capabilities: 1, supportedButtons: 0xf7ff });
    expect(mappedButton(17, 2)).toBe(0x100000);
    for (const kind of [0, 1, 3]) expect(mappedButton(17, kind)).toBe(0);
  });

  it("announces analog triggers and rumble only when available", () => {
    const xbox = pad("045e-0b20-Xbox", 6);
    expect(gamepadMetadata({ ...xbox, vibrationActuator: {} })).toEqual({ kind: 1, capabilities: 0, supportedButtons: 0xf300 });
    const pro = pad("057e-2009-Pro Controller");
    expect(gamepadMetadata({ ...pro, vibrationActuator: { playEffect() {} } })).toEqual({
      kind: 3, capabilities: 3, supportedButtons: 0xf7ff,
    });
  });
});
