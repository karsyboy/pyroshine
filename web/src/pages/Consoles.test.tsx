import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/consoles.fixture.json";
import type { ClientsSnapshot, Console, ConsoleCopy, ConsolesSnapshot, PairedClient, PlayTimesSnapshot } from "../api/types";
import { ConsoleCard, ConsolesPage, CopyText, DeleteText, ResetText } from "./Consoles";

const fixture = fixtureJson as ConsolesSnapshot;
const [alex, family, sam] = fixture.consoles;
const daemon = vi.hoisted(() => ({
  connected: true,
  session: null as { phase: string } | null,
  consoles: null as ConsolesSnapshot | null,
  clients: null as ClientsSnapshot | null,
}));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon }));

const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'").replaceAll("\u00a0", " ");
const copy: ConsoleCopy = {
  source: "sam",
  name: "Sam copy",
  state: "copying",
  done_bytes: 2 * 2 ** 30,
  total_bytes: 8 * 2 ** 30,
  id: null,
  left_out: 0,
  games_left_out: false,
  error: null,
};
const page = (consoles: ConsolesSnapshot | null) => {
  daemon.consoles = consoles;
  return renderToStaticMarkup(<ConsolesPage navigate={() => {}} />);
};
beforeEach(() => {
  daemon.session = null;
});

describe("consoles page", () => {
  it.each([null, { consoles: [], shared_games_unavailable: null }])("explains consoles and offers to make one while there are none", (snapshot) => {
    const html = page(snapshot);
    expect(text(html)).toContain("A console is a separate Steam on this PC for one person");
    expect(html.match(/New console/g)).toHaveLength(1);
    expect(html).not.toContain("cannot share");
  });

  it("shows a card for each console", () => {
    const html = page(fixture);
    expect(html.match(/<section/g)).toHaveLength(3);
    for (const { name } of fixture.consoles) expect(html).toContain(`aria-label="${name}"`);
  });

  it("tells consoles with the same name apart", () => {
    const html = page({ ...fixture, consoles: [alex, { ...sam, id: "alex-2", name: "Alex" }] });
    expect(html).toContain("Alex (alex)");
    expect(html).toContain("Alex (alex-2)");
  });

  it("says why this PC cannot share its games", () => {
    const html = page({ ...fixture, shared_games_unavailable: "The kernel is too old. Run `uname -r`." });
    expect(html).toContain("This PC cannot share its games with consoles");
    expect(html).toContain("The kernel is too old.");
    expect(html).toMatch(/<code[^>]*>uname -r<\/code>/);
  });

  it("says how a copy goes and how it ended", () => {
    const shown = (changes: Partial<ConsoleCopy>) => text(page({ ...fixture, copy: { ...copy, ...changes } }));
    expect(shown({})).toContain("Copying to “Sam copy”: 2.0 GiB of 8.0 GiB");
    expect(shown({})).toContain("Starting this console stops the copy.");
    expect(shown({})).not.toContain("is ready");
    expect(shown({ total_bytes: 0 })).toContain("Copying to “Sam copy”Starting");
    expect(shown({ state: "waiting" })).toContain("It goes on when nothing streams.");
    const finished = shown({ state: "finished", id: "sam-copy", left_out: 3 });
    expect(finished).toContain("“Sam copy” is ready");
    expect(finished).toContain("3 files could not be copied.");
    expect(finished).toContain("That is normal");
    expect(shown({ state: "finished", id: "sam-copy", left_out: 1, games_left_out: true })).toContain("1 file could not be copied. A folder could not be read, so games may be missing.");
    expect(finished).not.toContain("Copying to");
    expect(shown({ state: "failed", error: "The disk is full." })).toContain("There is no console “Sam copy”The disk is full.");
  });

  it("uses no word that only its makers know", () => {
    const shown = text(page({ ...fixture, shared_games_unavailable: "x", copy })).toLowerCase();
    for (const word of ["overlay", "layer", "mount", "sandbox", "profile"]) expect(shown).not.toContain(word);
  });
});

describe("console card", () => {
  const card = (console: Console, streaming = false, copy: ConsoleCopy | null = null, playTimes: PlayTimesSnapshot | null = null) =>
    renderToStaticMarkup(
      <ConsoleCard
        console={console}
        consoles={fixture.consoles}
        copy={copy}
        playTimes={playTimes}
        streaming={streaming}
        navigate={() => {}}
        onEdit={() => {}}
        onCopy={() => {}}
        onStopCopy={() => {}}
        onReset={() => {}}
        onDelete={() => {}}
      />,
    );
  const disabled = (html: string) =>
    [...html.matchAll(/<button([^>]*)>(.*?)<\/button>/g)].filter(([, attributes]) => attributes.includes("disabled=")).map(([, , content]) => text(content));

  it("shows its devices, games and space", () => {
    const shown = text(card(alex));
    expect(shown).toContain("Handheld");
    expect(shown).toContain("TV (may switch to it)");
    expect(shown).toContain("All of this PC's installed games");
    expect(shown).toContain("Sees only its own");
    expect(shown).toContain("6.0 GiB");
    expect(text(card(sam))).toContain("2 chosen games");
    expect(text(card(sam))).toContain("Choose a device");
  });

  it("shows a mark if it empties itself, and nothing about that otherwise", () => {
    expect(text(card({ ...sam, empties_itself: true }))).toMatch(/After each use\s*Empties itself/);
    for (const console of [alex, family, sam]) expect(text(card(console))).not.toContain("After each use");
  });

  it("shows how long it was played, and what", () => {
    const hour = 3_600_000;
    const times: PlayTimesSnapshot = {
      recent_days: 7,
      days: 30,
      consoles: [
        { id: "alex", recent_ms: 2 * hour, played_ms: 9 * hour, games: [{ title: "Harbor Lights", played_ms: 6 * hour }, { title: "<b>Moss</b>", played_ms: hour }] },
        { id: "family", recent_ms: 0, played_ms: hour, games: [] },
      ],
    };
    const html = card(alex, false, null, times);
    expect(text(html)).toContain("Played2 h in the last 7 days9 h in the last 30 days");
    expect(html.match(/<li/g)).toHaveLength(4);
    expect(text(html)).toContain("Harbor Lights (6 h)");
    expect(html).toContain("<bdi>&lt;b&gt;Moss&lt;/b&gt;</bdi> (1\u00a0h)");
    // Only Steam itself was open.
    expect(text(card(family, false, null, times))).toContain("Played1 h in the last 30 days");
    expect(card(family, false, null, times)).not.toContain("Most played");
    // Never played: as if there were no play times.
    expect(card(sam, false, null, times)).toBe(card(sam));
    expect(card(sam)).not.toContain("layed");
  });

  it("cannot be copied, reset or deleted while it is on", () => {
    expect(disabled(card(alex))).toEqual(["Copy", "Reset", "Delete"]);
    expect(card(alex)).toContain("End the session on Home");
    expect(disabled(card({ ...alex, in_session: false }))).toEqual([]);
  });

  it("stays as it is while it is copied, and no other one is copied meanwhile", () => {
    expect(disabled(card(sam, false, copy))).toEqual(["Copy", "Reset", "Delete"]);
    expect(card(sam, false, copy)).toContain("Stop copying");
    const other = { ...alex, in_session: false };
    expect(disabled(card(other, false, copy))).toEqual(["Copy"]);
    expect(card(other, false, copy)).not.toContain("Stop copying");
    expect(disabled(card(other, false, { ...copy, state: "finished" }))).toEqual([]);
  });

  it("cannot be deleted while the settings use it", () => {
    expect(disabled(card(family))).toEqual(["Delete"]);
    expect(text(card(family))).toContain("The settings always run “Family games” in it.");
  });

  it("says when its space is measured", () => {
    expect(card(family)).toContain("Measuring…");
    expect(card(family, true)).toContain("Measured when nothing streams");
  });
});

describe("what an action does", () => {
  it("a reset names what goes and what stays, with sizes", () => {
    const reset = (games: boolean) => text(renderToStaticMarkup(<ResetText console={alex} games={games} onGames={() => {}} />));
    expect(reset(false)).toContain("Deleted: the Steam sign-in, all settings and all saves (5.0 GiB)");
    expect(reset(false)).toContain("the games it installed and this PC's own games");
    expect(reset(false)).toContain("Also delete the games and updates it downloaded (1.0 GiB)");
    expect(reset(true)).not.toContain("the games it installed and");
    expect(reset(true)).toContain("Kept: the console, its devices, the play times on its card and this PC's own games.");
  });

  it("a copy says what it takes and whose sign-in it has", () => {
    const shown = (console: Console, reset = false, streaming = false) =>
      text(renderToStaticMarkup(<CopyText console={console} streaming={streaming} reset={reset} onReset={() => {}} />));
    expect(shown(alex)).toContain("Space: Up to 6.0 GiB.");
    expect(shown(alex)).toContain("signed in with the same Steam account, and Steam may ask to sign in again");
    expect(shown(alex, true)).toContain("Space: Up to 1.0 GiB.");
    expect(shown(alex, true)).toContain("The person signs in to Steam in the copy.");
    expect(shown(alex, true)).toContain("For somebody you do not know, make a new console instead.");
    expect(shown(sam)).toContain("Space: Usually none.");
    expect(shown({ ...sam, empties_itself: true })).toContain("It empties itself after each use, too.");
    expect(shown(sam)).not.toContain("empties itself");
    expect(shown(family)).toContain("Space: Measuring…");
    expect(shown(family, false, true)).toContain("It is measured when nothing streams.");
  });

  const client = (fingerprint: string, console_only: boolean, console_choices: string[] = []) =>
    ({ fingerprint, label: null, settings: { console: "alex", console_choices, console_only } }) as unknown as PairedClient;
  const remove = (console: Console, clients: PairedClient[]) => text(renderToStaticMarkup(<DeleteText console={console} clients={clients} />));

  it("a delete names its devices and where they go", () => {
    const shown = remove(alex, [client("ab".repeat(32), false)]);
    expect(shown).toContain("(6.0 GiB)");
    expect(shown).toContain("This PC's own games and saves stay.");
    // The TV may only switch to it.
    expect(shown).toContain("Handheld goes back to this PC's own Steam.");
    expect(shown).not.toContain("offered nothing");
    expect(remove(sam, [])).not.toContain("back to");
  });

  it("a delete warns about a device that is limited to the console", () => {
    const shown = remove(alex, [client("ab".repeat(32), true)]);
    expect(shown).not.toContain("back to");
    expect(shown).toContain("Unnamed device may use only its console, so it is offered nothing");
  });
});
