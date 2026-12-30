import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ConsolesSnapshot, SharedGame } from "../api/types";
import { ConsoleForm, GamePicker, SHOWN_GAMES, draftOf, newConsole, problem, settingsOf } from "./ConsoleDialog";

const { consoles } = fixtureJson as ConsolesSnapshot;
const [alex, family, sam] = consoles;
const games: SharedGame[] = [
  { app_id: 100, title: "Harbor Lights", size_bytes: 2 ** 30 },
  { app_id: 300, title: "Moss & Iron", size_bytes: null },
];

describe("console settings", () => {
  it("send only what a console's settings are, unchanged", () => {
    for (const { name, color, view, shared_games } of consoles) {
      const console = consoles.find((candidate) => candidate.name === name)!;
      expect(settingsOf(draftOf(console))).toEqual({ name, color, view, shared_games });
    }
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
