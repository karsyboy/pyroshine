import { describe, expect, it } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { Console, ConsolesSnapshot, PairedClient, PlayTimesSnapshot } from "../api/types";
import { backToMain, COLORS, consoleLabel, copyName, freeColor, labelOf, list, playedTexts, playTime, sizeText, MAX_NAME, nameProblem, textOn } from "./consoles";

const { consoles } = fixtureJson as ConsolesSnapshot;
const [alex, family, sam] = consoles;

describe("console names", () => {
  it("add the id only where two consoles have the same name", () => {
    expect(consoleLabel(alex, consoles)).toBe("Alex");
    const restored: Console = { ...alex, id: "alex-2", name: "alex" };
    expect([alex, restored].map((console) => consoleLabel(console, [...consoles, restored]))).toEqual(["Alex (alex)", "alex (alex-2)"]);
  });

  it("cover the Main console and consoles that it does not have", () => {
    expect(["@host", "sam", "gone"].map((id) => labelOf(id, consoles))).toEqual(["Main console", "Sam", "gone (not on this PC)"]);
  });

  it("of a copy are free and fit", () => {
    expect(copyName("Alex", consoles)).toBe("Alex copy");
    expect(copyName("Alex", [{ name: "alex COPY" }, { name: "Alex copy 2" }])).toBe("Alex copy 3");
    const long = copyName("🎮".repeat(MAX_NAME), consoles);
    expect([...long]).toHaveLength(MAX_NAME);
    expect(long.endsWith("🎮 copy")).toBe(true);
    expect(nameProblem(" sam ", consoles)).toBe("Another console has this name.");
    expect(nameProblem("main console", [])).toBe("Another console has this name.");
    expect(nameProblem("  ", [])).toBe("Enter a name.");
  });

  it("make a readable list", () => {
    expect([[], ["TV"], ["TV", "Tablet"], ["TV", "Tablet", "Phone"]].map(list)).toEqual(["", "TV", "TV and Tablet", "TV, Tablet and Phone"]);
  });
});

describe("console colors", () => {
  it("offer a new console one that no other has", () => {
    expect(freeColor(consoles)).toBe("#3f9a5f");
    expect(freeColor([])).toBe(COLORS[0].value);
    const all = COLORS.map(({ value }) => ({ color: value }));
    expect(freeColor(all)).toBe(COLORS[0].value);
    expect(freeColor(all, "#123456")).toBe("#123456");
  });

  it("keep the letter readable", () => {
    expect([textOn("#000000"), textOn("#ffffff"), textOn("#d09a2f")]).toEqual(["#ffffff", "#000000", "#000000"]);
  });
});

describe("play times", () => {
  const minute = 60_000;

  it("are in hours and minutes", () => {
    const texts = [45, 60, 200, 49 * 60 + 5].map((minutes) => playTime(minutes * minute + 59_999));
    expect(texts.map((text) => text.replaceAll("\u00a0", " "))).toEqual(["45 min", "1 h", "3 h 20 min", "49 h 5 min"]);
  });

  it("name the periods that they are for", () => {
    const text = (recent: number, played: number, recent_days = 7, days = 30) =>
      playedTexts({ id: "alex", recent_ms: recent * minute, played_ms: played * minute, games: [] }, { recent_days, days, consoles: [] } as PlayTimesSnapshot).map((line) => line.replaceAll("\u00a0", " "));
    expect(text(200, 725)).toEqual(["3 h 20 min in the last 7 days", "12 h 5 min in the last 30 days"]);
    // Not this week.
    expect(text(0, 725)).toEqual(["12 h 5 min in the last 30 days"]);
    // The history keeps less.
    expect(text(200, 725, 7, 14)).toEqual(["3 h 20 min in the last 7 days", "12 h 5 min in the last 14 days"]);
    expect(text(200, 200, 7, 7)).toEqual(["3 h 20 min in the last 7 days"]);
    expect(text(200, 200, 1, 1)).toEqual(["3 h 20 min in the last day"]);
  });
});

it("says what a console's space is used for", () => {
  expect(sizeText(alex.sizes!)).toBe("6.0 GiB: 5.0 GiB of Steam, settings and saves, 1.0 GiB of games");
  expect(sizeText({ ...alex.sizes!, games_bytes: 0 })).toBe("5.0 GiB of Steam, settings and saves");
  expect(sizeText({ ...alex.sizes!, home_bytes: 0 })).toBe("1.0 GiB of games");
  expect(sizeText(sam.sizes!)).toContain("Nothing yet");
  expect(sizeText({ ...sam.sizes!, home_bytes: 40_000 })).toContain("Nothing yet");
});

it("knows the devices that deleting a console gives the Main console", () => {
  const device = (...console_choices: string[]) => ({ settings: { console_choices } }) as PairedClient;
  expect(backToMain(alex, [device("alex"), device("alex", "sam"), device("sam"), device()])).toEqual([device("alex")]);
  expect(backToMain(family, [device("alex")])).toEqual([]);
});
