import { describe, expect, it } from "vitest";
import fixtureJson from "../api/profiles.fixture.json";
import type { Profile, ProfilesSnapshot, PairedClient, PlayTimesSnapshot } from "../api/types";
import { assignments, backToMain, COLORS, comesWithMain, profileLabel, profilesOf, copyName, deviceName, faceOf, freeColor, hasMainProfile, labelOf, list, mainChange, playedTexts, playTime, sizeText, MAX_NAME, nameProblem, textOn } from "./profiles";

const { profiles } = fixtureJson as ProfilesSnapshot;
const [alex, family, sam] = profiles;

describe("profile names", () => {
  it("add the id only where two profiles have the same name", () => {
    expect(profileLabel(alex, profiles)).toBe("Alex");
    const restored: Profile = { ...alex, id: "alex-2", name: "alex" };
    expect([alex, restored].map((profile) => profileLabel(profile, [...profiles, restored]))).toEqual(["Alex (alex)", "alex (alex-2)"]);
  });

  it("come with what their badge shows", () => {
    const snapshot = fixtureJson as ProfilesSnapshot;
    expect(faceOf("sam", snapshot)).toMatchObject({ name: "Sam", color: "#d05a3f", icon: "rocket" });
    expect(faceOf("@host", snapshot)).toEqual({ name: "Main profile", color: null, icon: "tv" });
    expect(faceOf("gone", snapshot)).toEqual({ name: "gone", color: null });
    expect(faceOf("@host", null).icon).toBeUndefined();
  });

  it("cover the Main profile and profiles that it does not have", () => {
    expect(["@host", "sam", "gone"].map((id) => labelOf(id, profiles))).toEqual(["Main profile", "Sam", "gone (not on this PC)"]);
  });

  it("of a copy are free and fit", () => {
    expect(copyName("Alex", profiles)).toBe("Alex copy");
    expect(copyName("Alex", [{ name: "alex COPY" }, { name: "Alex copy 2" }])).toBe("Alex copy 3");
    const long = copyName("🎮".repeat(MAX_NAME), profiles);
    expect([...long]).toHaveLength(MAX_NAME);
    expect(long.endsWith("🎮 copy")).toBe(true);
    expect(nameProblem(" sam ", profiles)).toBe("Another profile has this name.");
    expect(nameProblem("main profile", [])).toBe("Another profile has this name.");
    expect(nameProblem("  ", [])).toBe("Enter a name.");
  });

  it("make a readable list", () => {
    expect([[], ["TV"], ["TV", "Tablet"], ["TV", "Tablet", "Phone"]].map(list)).toEqual(["", "TV", "TV and Tablet", "TV, Tablet and Phone"]);
  });
});

describe("profile colors", () => {
  it("offer a new profile one that no other has", () => {
    expect(freeColor(profiles)).toBe("#3f9a5f");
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
      playedTexts({ id: "alex", recent_ms: recent * minute, played_ms: played * minute, games: [] }, { recent_days, days, profiles: [] } as PlayTimesSnapshot).map((line) => line.replaceAll("\u00a0", " "));
    expect(text(200, 725)).toEqual(["3 h 20 min in the last 7 days", "12 h 5 min in the last 30 days"]);
    // Not this week.
    expect(text(0, 725)).toEqual(["12 h 5 min in the last 30 days"]);
    // The history keeps less.
    expect(text(200, 725, 7, 14)).toEqual(["3 h 20 min in the last 7 days", "12 h 5 min in the last 14 days"]);
    expect(text(200, 200, 7, 7)).toEqual(["3 h 20 min in the last 7 days"]);
    expect(text(200, 200, 1, 1)).toEqual(["3 h 20 min in the last day"]);
  });
});

it("says what a profile's space is used for", () => {
  expect(sizeText(alex.sizes!)).toBe("6.0 GiB: 5.0 GiB of Steam, settings and saves, 1.0 GiB of games");
  expect(sizeText({ ...alex.sizes!, games_bytes: 0 })).toBe("5.0 GiB of Steam, settings and saves");
  expect(sizeText({ ...alex.sizes!, home_bytes: 0 })).toBe("1.0 GiB of games");
  expect(sizeText(sam.sizes!)).toContain("Nothing yet");
  expect(sizeText({ ...sam.sizes!, home_bytes: 40_000 })).toContain("Nothing yet");
});

const device = (profile_choices: string[], id = "ab", desktop_mode = true) =>
  ({ label: null, fingerprint: id.repeat(32), settings: { profile_choices, desktop_mode } }) as unknown as PairedClient;

it("knows the devices that deleting a profile gives the Main profile", () => {
  expect(backToMain(alex, [device(["alex"]), device(["alex", "sam"]), device(["sam"]), device([])])).toEqual([device(["alex"])]);
  expect(backToMain(family, [device(["alex"])])).toEqual([]);
});

describe("device names", () => {
  it("get a part of the fingerprint only where two are the same", () => {
    const named = (label: string | null, id: string) => ({ label, fingerprint: id.repeat(32) });
    const all = [named("TV", "ab"), named("tv", "cd"), named("Phone", "ef"), named(null, "12")];
    expect(all.map((one) => deviceName(one, all))).toEqual(["TV (ABAB ABAB)", "tv (CDCD CDCD)", "Phone", "Unnamed device"]);
  });
});

describe("a device's profiles", () => {
  it("are named with the Main profile first, which it also has by default", () => {
    const names = (...choices: string[]) => profilesOf(device(choices), profiles);
    expect(names()).toEqual(["Main profile"]);
    expect(names("sam", "alex", "@host")).toEqual(["Main profile", "Alex", "Sam"]);
    expect(names("sam", "gone")).toEqual(["gone (not on this PC)", "Sam"]);
    expect(names("@none")).toEqual([]);
    expect([[], ["@host", "sam"], ["sam"], ["@none"]].map((choices) => hasMainProfile(device(choices)))).toEqual([true, true, false, false]);
  });

  it("say what comes with the Main profile", () => {
    expect(comesWithMain([device([])])).toBe("this PC's own Steam and other applications, and Desktop Mode");
    expect(comesWithMain([device([], "ab", false)])).toBe("this PC's own Steam and other applications");
    expect(comesWithMain([device([]), device([], "cd", false)])).toContain("Desktop Mode where it is on");
  });

  it.each<[string[], string, boolean, boolean, string | null]>([
    // The first profile takes the Main profile's place, unless that is to stay or was given.
    [[], "alex", true, false, "replaced"],
    [[], "alex", true, true, "kept"],
    [["@host"], "alex", true, false, "kept"],
    [["sam"], "alex", true, false, null],
    [["@host", "sam"], "alex", true, false, null],
    [["@none"], "alex", true, false, null],
    // The last one brings it back.
    [["alex"], "alex", false, false, "returned"],
    [["alex", "sam"], "alex", false, false, null],
    [["alex", "@host"], "alex", false, false, null],
    // The Main profile itself, which a device with nothing else cannot lose.
    [["alex"], "@host", true, false, "given"],
    [["@none"], "@host", true, false, "given"],
    [["alex", "@host"], "@host", false, false, "taken"],
    [["@host"], "@host", false, false, null],
    [[], "@host", true, false, null],
    // Nothing changes.
    [["alex"], "alex", true, false, null],
    [[], "alex", false, false, null],
  ])("%j, %s wanted %s, keeping %s: %s", (choices, id, wanted, keepMain, change) => {
    expect(mainChange(device(choices), id, wanted, keepMain)).toBe(change);
  });
});

describe("what is sent", () => {
  const [tv, phone, tablet, handheld] = [device(["alex", "@host"], "aa"), device([], "bb"), device(["alex"], "cc"), device(["@host"], "dd")];
  const all = [tv, phone, tablet, handheld];
  const print = (client: PairedClient) => client.fingerprint;
  const send = (id: string, wanted: [PairedClient, boolean][], keep: PairedClient[] = [], clients = all) =>
    assignments(id, clients, new Map(wanted.map(([client, on]) => [print(client), on])), new Set(keep.map(print)));

  it("is every device of the profile, with the changed ones", () => {
    expect(send("alex", [[phone, true], [tablet, false]])).toEqual([{ id: "alex", clients: [tv, phone].map(print) }]);
    expect(send("sam", [])).toEqual([{ id: "sam", clients: [] }]);
  });

  it("leaves out for the Main profile those that have it by default", () => {
    expect(send("@host", [[tablet, true]])).toEqual([{ id: "@host", clients: [tv, tablet, handheld].map(print) }]);
    expect(send("@host", [[tv, false]])).toEqual([{ id: "@host", clients: [print(handheld)] }]);
    expect(send("@host", [[phone, true]])).toEqual([{ id: "@host", clients: [tv, handheld].map(print) }]);
  });

  it("gives a device the Main profile before its first profile when it keeps both", () => {
    expect(send("alex", [[phone, true]], [phone])).toEqual([
      { id: "@host", clients: [tv, phone, handheld].map(print) },
      { id: "alex", clients: [tv, phone, tablet].map(print) },
    ]);
    // Not if it does not get the profile after all, or has the Main profile anyway.
    expect(send("alex", [[phone, false]], [phone])).toHaveLength(1);
    expect(send("alex", [[handheld, true]], [handheld])).toHaveLength(1);
  });

  it("names no device that was unpaired meanwhile", () => {
    expect(send("alex", [[phone, true]], [phone], [tv, tablet])).toEqual([{ id: "alex", clients: [tv, tablet].map(print) }]);
  });
});
