import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ConsolesSnapshot, SharedGame } from "../api/types";
import { ConsoleForm, GamePicker, LosesFilesText, SHOWN_GAMES, draftOf, losesFiles, newConsole, problem, settingsOf } from "./ConsoleDialog";

const { consoles } = fixtureJson as ConsolesSnapshot;
const [alex, family, sam] = consoles;
const games: SharedGame[] = [
  { app_id: 100, title: "Harbor Lights", size_bytes: 2 ** 30 },
  { app_id: 300, title: "Moss & Iron", size_bytes: null },
];

describe("console settings", () => {
  it("send only what a console's settings are, unchanged", () => {
    expect(settingsOf(draftOf(sam)).icon).toBe("rocket");
    for (const { name, color, icon, view, shared_games } of consoles) {
      const console = consoles.find((candidate) => candidate.name === name)!;
      expect(settingsOf(draftOf(console))).toEqual({ name, color, icon, view, shared_games });
    }
  });

  it("name that a console empties itself only if it does", () => {
    const guest = { ...sam, empties_itself: true };
    expect(settingsOf(draftOf(guest))).toMatchObject({ empties_itself: true });
    expect("empties_itself" in settingsOf({ ...draftOf(guest), emptiesItself: false })).toBe(false);
  });

  it("ask before files go that are there now, or may be", () => {
    const on = { ...draftOf(alex), emptiesItself: true };
    expect(losesFiles(on, alex)).toBe(true);
    expect(losesFiles(on, { ...alex, sizes: null })).toBe(true);
    expect(losesFiles(on, { ...alex, sizes: { home_bytes: 0, games_bytes: 0, copy_bytes: 0, measured_at_ms: 1 } })).toBe(false);
    expect(losesFiles(on, { ...alex, sizes: { home_bytes: 0, games_bytes: 5, copy_bytes: 0, measured_at_ms: 1 } })).toBe(true);
    expect(losesFiles(on, { ...alex, empties_itself: true })).toBe(false);
    expect(losesFiles(on)).toBe(false);
    expect(losesFiles(draftOf(alex), alex)).toBe(false);
    const html = renderToStaticMarkup(<LosesFilesText console={alex} />);
    expect(html).toContain("the games it installed itself (6.0 GiB)");
    expect(html).toContain("cannot be undone");
  });

  it("keep the chosen games while another choice is tried", () => {
    const draft = draftOf(sam);
    expect(settingsOf({ ...draft, games: "all" }).shared_games).toBe("all");
    expect(settingsOf({ ...draft, games: "all", chosen: draft.chosen }).name).toBe("Sam");
    expect(settingsOf({ ...draft, games: "chosen" }).shared_games).toEqual([100, 200]);
  });

  it("start a new console with the PC's games, if it can share them", () => {
    expect(newConsole(consoles, null)).toEqual({ name: "", color: "#3f9a5f", view: "short", shared_games: "all" });
    expect(newConsole([], "The kernel is too old.").shared_games).toBe("none");
  });

  it("say why they cannot be saved", () => {
    const draft = draftOf(sam);
    expect(problem(draft, [alex, family])).toBeNull();
    expect(problem({ ...draft, name: "  " }, [])).toBe("Enter a name.");
    expect(problem({ ...draft, name: " alex " }, [alex])).toBe("Another console has this name.");
    expect(problem({ ...draft, chosen: [] }, [])).toContain("at least one game");
  });
});

describe("console form", () => {
  const form = (props: Partial<Parameters<typeof ConsoleForm>[0]> = {}) =>
    renderToStaticMarkup(<ConsoleForm draft={draftOf(newConsole([], null))} onChange={() => {}} games={null} unavailable={null} {...props} />);

  it("asks a new console only for its name, color and games", () => {
    const html = form();
    expect(html).toContain("All installed games");
    expect(html).toContain("Steam Families");
    expect(html).not.toContain("Files it sees");
    expect(html).not.toContain("Search games");
  });

  it("says what emptying itself means before it is chosen", () => {
    const html = form();
    for (const text of ["Empties itself after each use", "the Steam sign-in, all settings, all saves and the games it installed itself", "does not end"]) {
      expect(html).toContain(text);
    }
  });

  it("lets a console either empty itself or see this PC's files, and says why", () => {
    const disabled = (html: string) => (html.match(/<input[^>]*disabled=""[^>]*>/g) ?? []).map((input) => input.match(/type="(\w+)"/)![1]);
    const whole = form({ draft: { ...draftOf(alex), view: "whole" }, editing: alex });
    expect(disabled(whole)).toEqual(["checkbox"]);
    expect(whole).toContain("First choose");
    const empties = form({ draft: { ...draftOf(alex), emptiesItself: true }, editing: alex });
    expect(disabled(empties)).toEqual(["radio"]);
    expect(empties).toContain("Not possible while it empties itself");
    expect(disabled(form({ draft: draftOf(alex), editing: alex }))).toEqual([]);
  });

  it("offers an existing one what it sees, and says where its files are", () => {
    const html = form({ draft: draftOf(family), editing: family });
    expect(html).toContain("Only its own files");
    expect(html).toContain("/home/user/.local/share/moonshine/profiles/family");
    expect(html.match(/value="whole"[^>]*checked|checked=""[^>]*value="whole"/)).not.toBeNull();
  });

  it("warns about shared games that this PC cannot share", () => {
    expect(form({ unavailable: "The kernel is too old." })).toContain("cannot share its games now");
    expect(form({ unavailable: "The kernel is too old.", draft: draftOf(family) })).not.toContain("cannot share");
  });
});

describe("game picker", () => {
  const picker = (chosen: number[], shared: SharedGame[] | null = games) => renderToStaticMarkup(<GamePicker games={shared} chosen={chosen} onChange={() => {}} />);

  it("ticks the chosen games and names the size where it is known", () => {
    const html = picker([100]);
    expect(html).toContain("Harbor Lights");
    expect(html).toContain("1.0 GiB");
    expect(html.match(/checked=""/g)).toHaveLength(1);
    expect(html).toContain("1 game chosen");
  });

  it("keeps a chosen game that is not installed now", () => {
    expect(picker([100, 200])).toContain("1 chosen game is not installed on this PC now");
    expect(picker([100])).not.toContain("not installed");
  });

  it("handles no games, loading and thousands of games", () => {
    expect(picker([], [])).toContain("No installed Steam games were found");
    expect(picker([], null)).toContain("Loading the games");
    const many = Array.from({ length: 3000 }, (_, n) => ({ app_id: n, title: `Game ${n}`, size_bytes: null }));
    const html = picker([], many);
    expect(html.match(/type="checkbox"/g)).toHaveLength(SHOWN_GAMES);
    expect(html).toContain("2900 more. Search to find them.");
  });
});
