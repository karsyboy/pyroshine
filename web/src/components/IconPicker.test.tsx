import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { ProfileBadge } from "./ProfileParts";
import { fileProblem, IconChoices, MAX_PICTURE } from "./IconPicker";

const builtin = [
  { name: "star", label: "Star" },
  { name: "tv", label: "TV" },
];
const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'");
const choices = (icon: string | undefined, more: Partial<Parameters<typeof IconChoices>[0]> = {}) =>
  renderToStaticMarkup(
    <IconChoices name="Alex" color="#3f7fd0" icon={icon} builtin={builtin} picture={undefined} busy={false} onChange={() => {}} onUpload={() => {}} {...more} />,
  );
/// The names of the choices, the chosen one with a star.
const radios = (html: string) =>
  (html.match(/<input[^>]*type="radio"[^>]*>/g) ?? []).map((input) => (input.includes("checked") ? "*" : "") + input.match(/aria-label="([^"]*)"/)![1]);

describe("a profile's badge", () => {
  it("is the server's picture, or the letter", () => {
    const badge = (icon?: string) => renderToStaticMarkup(<ProfileBadge profile={{ name: "Alex", color: "#3f7fd0", icon }} />);
    expect(badge("star")).toContain('src="/api/v1/profiles/icon?icon=star&amp;color=%233f7fd0"');
    expect(badge()).not.toContain("<img");
    expect(text(badge())).toBe("A");
  });
});

describe("the icon of a profile", () => {
  it("is the letter, one of the server's, or a picture, each with a name", () => {
    expect(radios(choices(undefined))).toEqual(["*Letter", "Star", "TV"]);
    expect(radios(choices("tv"))).toEqual(["Letter", "Star", "*TV"]);
    expect(radios(choices("picture:ab", { picture: "picture:ab" }))).toEqual(["Letter", "Star", "TV", "*Your own picture"]);
    // One group for the arrow keys.
    expect(new Set(choices("tv").match(/name="profile-icon"/g)).size).toBe(1);
  });

  it("keeps an uploaded picture while another icon is tried, and can remove it", () => {
    const tried = choices("star", { picture: "picture:ab" });
    expect(radios(tried)).toEqual(["Letter", "*Star", "TV", "Your own picture"]);
    expect(tried).not.toContain("Remove picture");
    expect(choices("picture:ab", { picture: "picture:ab" })).toContain("Remove picture");
  });

  it("says that it does not know one of a newer version, and leaves it", () => {
    const html = choices("volcano");
    expect(radios(html).some((name) => name.startsWith("*"))).toBe(false);
    expect(text(html)).toContain("An icon of a newer version.");
    expect(text(choices("volcano", { builtin: null }))).not.toContain("newer version");
  });

  it("cannot be changed while a picture is read", () => {
    const html = choices(undefined, { busy: true });
    expect(text(html)).toContain("Reading the picture…");
    expect((html.match(/<input[^>]*type="radio"[^>]*>/g) ?? []).every((input) => input.includes("disabled"))).toBe(true);
  });

  it("is not sent when it is too long", () => {
    expect(fileProblem({ size: MAX_PICTURE })).toBeNull();
    expect(fileProblem({ size: MAX_PICTURE + 1 })).toContain("8 MB");
  });
});
