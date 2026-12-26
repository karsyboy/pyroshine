import { describe, expect, it } from "vitest";
import { characterKey, savedPercent, textEdit } from "../../public/stream/stream-touch.js";

describe("typing on a device's keyboard", () => {
  it("sends what was added", () => {
    expect(textEdit("___", "___h")).toEqual({ deletes: 0, text: "h" });
    expect(textEdit("___", "___héllo 🎮")).toEqual({ deletes: 0, text: "héllo 🎮" });
  });

  it("deletes with Backspace, also from the text at rest", () => {
    expect(textEdit("___hi", "___h")).toEqual({ deletes: 1, text: "" });
    expect(textEdit("___", "__")).toEqual({ deletes: 1, text: "" });
  });

  it("replaces the word that autocorrection changed", () => {
    expect(textEdit("___teh", "___the ")).toEqual({ deletes: 2, text: "he " });
  });

  it("counts an emoji as one character", () => {
    expect(textEdit("___🎮", "___")).toEqual({ deletes: 1, text: "" });
    expect(textEdit("___😀", "___😁")).toEqual({ deletes: 1, text: "😁" });
  });

  it("types every printable ASCII character as a key, and others as text", () => {
    for (let code = 0x20; code < 0x7f; code++) expect(characterKey(String.fromCharCode(code)), String.fromCharCode(code)).not.toBeNull();
    expect(characterKey("c")).toEqual({ code: 0x43, shift: false });
    expect(characterKey("C")).toEqual({ code: 0x43, shift: true });
    expect(characterKey(" ")).toEqual({ code: 0x20, shift: false });
    expect(characterKey("0")).toEqual({ code: 0x30, shift: false });
    expect(characterKey("@")).toEqual({ code: 0x32, shift: true });
    expect(characterKey("\\")).toEqual({ code: 0xdc, shift: false });
    expect(characterKey("’")).toEqual({ code: 0xde, shift: false });
    for (const other of ["é", "ß", "\u017f", "\u212a", "🎮"]) expect(characterKey(other)).toBeNull();
  });
});

describe("saved controller settings", () => {
  it("keeps a value in range and replaces others", () => {
    expect(savedPercent("85", [70, 120], 100)).toBe(85);
    for (const bad of [null, "", "abc", "10", "500"]) expect(savedPercent(bad, [70, 120], 100)).toBe(100);
  });
});
