import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { DIGIT_BUTTONS, PinForm, pinButtons, pinDigits } from "./ProfilePin";

const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'");
const form = (pin: string, shown: boolean, main = false, hasPin = false) => renderToStaticMarkup(<PinForm main={main} hasPin={hasPin} pin={pin} shown={shown} onPin={() => {}} onShown={() => {}} />);

describe("the PIN of a profile", () => {
  it("is four digits, whatever is typed or pasted", () => {
    expect(pinDigits("12a 3-45")).toBe("1234");
    expect(pinDigits("0")).toBe("0");
    expect(pinDigits("PIN")).toBe("");
  });

  it("has a button of the controller for every digit", () => {
    expect(DIGIT_BUTTONS.map((button) => button.digit).sort().join("")).toBe("0123456789");
    for (const controller of ["xbox", "playstation"] as const) {
      expect(new Set(DIGIT_BUTTONS.map((button) => button[controller])).size).toBe(10);
    }
    expect(pinButtons("1904", "xbox")).toEqual(["X", "View", "Menu", "RB"]);
    expect(pinButtons("1904", "playstation")).toEqual(["Square", "Create", "Options", "R1"]);
  });

  it("is hidden until the operator wants to see it, and then also as buttons", () => {
    const hidden = form("1904", false);
    expect(hidden).toContain('type="password"');
    expect(text(hidden)).not.toContain("On a controller:");
    const shown = form("1904", true);
    expect(shown).toContain('type="text"');
    expect(text(shown)).toContain("On a controller: X, View, Menu, RB (PlayStation: Square, Create, Options, R1)");
    expect(text(form("", true))).not.toContain("On a controller:");
  });

  it("says what it is for, and what the Main profile's does not cover", () => {
    expect(text(form("", false))).toContain("types the PIN in the stream first");
    expect(text(form("", false))).not.toContain("Desktop Mode");
    expect(text(form("", false, true))).toContain("Desktop Mode does not ask for it");
    expect(form("", false, false, true)).toContain("New PIN");
  });
});
