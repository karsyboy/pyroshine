import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";
import fixtureJson from "../api/profiles.fixture.json";
import type { ClientsSnapshot, Profile, ProfileCopy, ProfilesSnapshot, PairedClient, PlayTimesSnapshot } from "../api/types";
import { ProfileCard, ProfilesPage, CopyText, DeleteText, MainProfileCard, ResetText } from "./Profiles";

const fixture = fixtureJson as ProfilesSnapshot;
const [alex, family, sam] = fixture.profiles;
const daemon = vi.hoisted(() => ({
  connected: true,
  session: null as { phase: string } | null,
  profiles: null as ProfilesSnapshot | null,
  clients: null as ClientsSnapshot | null,
}));
vi.mock("../state/daemon", () => ({ useDaemon: () => daemon }));

const text = (html: string) => html.replace(/<style.*?<\/style>|<[^>]+>/g, "").replaceAll("&#x27;", "'").replaceAll("\u00a0", " ");
const copy: ProfileCopy = {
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
const device = (label: string | null, id: string, profile_choices: string[], desktop_mode = true) =>
  ({ label, fingerprint: id.repeat(32), settings: { profile_choices, desktop_mode } }) as unknown as PairedClient;
/// The devices of the fixture.
const paired = [device("Handheld", "ab", ["alex"]), device("TV", "cd", ["alex", "@host"]), device("Phone", "ef", [])];
const page = (profiles: ProfilesSnapshot | null, clients: PairedClient[] = paired) => {
  daemon.profiles = profiles;
  daemon.clients = { clients, legacy_client_ids: [] } as unknown as ClientsSnapshot;
  return renderToStaticMarkup(<ProfilesPage navigate={() => {}} />);
};
beforeEach(() => {
  daemon.session = null;
});

describe("profiles page", () => {
  it.each([null, { profiles: [], shared_games_unavailable: null }])("explains profiles and offers to make one while there are none", (snapshot) => {
    const html = page(snapshot);
    expect(text(html)).toContain("A profile is a separate Steam on this PC for one person");
    expect(html.match(/New profile/g)).toHaveLength(1);
    expect(html).not.toContain("cannot share");
    // Settings has the devices of Desktop Mode then.
    expect(html).not.toContain("<section");
    expect(html).not.toContain("Choose devices");
  });

  it("offers a device without any profile a way out, also when there are no profiles", () => {
    const lost = device("Tablet", "12", ["@none"]);
    for (const snapshot of [fixture, { profiles: [], shared_games_unavailable: null }]) {
      const html = page(snapshot, [...paired, lost]);
      expect(text(html)).toContain("Tablet is offered nothing");
      expect(text(html)).toContain("Give it the Main profile");
      expect(text(page(snapshot))).not.toContain("offered nothing");
    }
  });

  it("lists who can have Desktop Mode, with a switch for each", () => {
    const html = page(fixture, [device("Handheld", "ab", ["alex"]), device("TV", "cd", ["alex", "@host"], false), device("Phone", "ef", [])]);
    const section = html.slice(html.indexOf('aria-label="Devices that see Desktop Mode"'));
    const switches = section.match(/<input[^>]*type="checkbox"[^>]*>/g) ?? [];
    expect(switches.map((input) => input.includes("checked"))).toEqual([false, true]);
    expect(text(section)).toContain("Never for Handheld: it does not have the Main profile.");
  });

  it("shows a card for each profile, the Main profile first", () => {
    const html = page(fixture);
    const cards = [...html.matchAll(/<section[^>]*aria-label="([^"]*)"/g)].map((match) => match[1]);
    expect(cards).toEqual(["Main profile", "Alex", "family", "Sam", "Devices that see Desktop Mode"]);
  });

  it("tells profiles with the same name apart", () => {
    const html = page({ ...fixture, profiles: [alex, { ...sam, id: "alex-2", name: "Alex" }] });
    expect(html).toContain("Alex (alex)");
    expect(html).toContain("Alex (alex-2)");
  });

  it("says why this PC cannot share its games", () => {
    const html = page({ ...fixture, shared_games_unavailable: "The kernel is too old. Run `uname -r`." });
    expect(html).toContain("This PC cannot share its games with profiles");
    expect(html).toContain("The kernel is too old.");
    expect(html).toMatch(/<code[^>]*>uname -r<\/code>/);
  });

  it("says how a copy goes and how it ended", () => {
    const shown = (changes: Partial<ProfileCopy>) => text(page({ ...fixture, copy: { ...copy, ...changes } }));
    expect(shown({})).toContain("Copying to “Sam copy”: 2.0 GiB of 8.0 GiB");
    expect(shown({})).toContain("Starting this profile stops the copy.");
    expect(shown({})).not.toContain("is ready");
    expect(shown({ total_bytes: 0 })).toContain("Copying to “Sam copy”Starting");
    expect(shown({ state: "waiting" })).toContain("It goes on when nothing streams.");
    const finished = shown({ state: "finished", id: "sam-copy", left_out: 3 });
    expect(finished).toContain("“Sam copy” is ready");
    expect(finished).toContain("3 files could not be copied.");
    expect(finished).toContain("That is normal");
    expect(shown({ state: "finished", id: "sam-copy", left_out: 1, games_left_out: true })).toContain("1 file could not be copied. A folder could not be read, so games may be missing.");
    expect(finished).not.toContain("Copying to");
    expect(shown({ state: "failed", error: "The disk is full." })).toContain("There is no profile “Sam copy”The disk is full.");
  });

  it("uses no word that only its makers know", () => {
    const shown = text(page({ ...fixture, shared_games_unavailable: "x", copy })).toLowerCase();
    for (const word of ["overlay", "layer", "mount", "sandbox", "console"]) expect(shown).not.toContain(word);
  });
});

describe("Main profile card", () => {
  const main = fixture.main_profile!;
  const card = (changes: Partial<typeof main> = {}) =>
    text(renderToStaticMarkup(<MainProfileCard main={{ ...main, ...changes }} clients={paired} navigate={() => {}} onDevices={() => {}} onIcon={() => {}} />));

  it("tells devices that have it by default from those it was given to", () => {
    expect(card()).toMatch(/Devices\s*TV\s*By default\s*Phone\s*You gave it no profile, so it has this one\./);
    expect(card({ clients: [main.clients[0]] })).not.toContain("By default");
    expect(card({ clients: [main.clients[1]] })).not.toContain("DevicesNone yet");
    expect(card({ clients: [] })).toContain("DevicesNone yet");
  });

  it("has an icon, and can be neither copied, reset nor deleted", () => {
    for (const button of ["Copy", "Reset", "Delete"]) expect(card()).not.toContain(button);
    expect(card()).toContain("Change icon");
    expect(card()).not.toMatch(/Change(?! icon)/);
  });

  it("can have a PIN while there are other profiles", () => {
    const withPin = (has_pin: boolean, others: boolean) =>
      text(renderToStaticMarkup(<MainProfileCard main={{ ...main, has_pin }} clients={paired} navigate={() => {}} onDevices={() => {}} onIcon={() => {}} onPin={others ? () => {} : undefined} />));
    expect(withPin(false, true)).toContain("Set PIN");
    expect(withPin(true, true)).toMatch(/Main profilePIN.*Change PIN/);
    // Alone, its PIN locks nothing, whatever was set before the other profiles went.
    expect(withPin(true, false)).not.toContain("PIN");
    expect(text(page(fixture))).toContain("Set PIN");
    expect(text(page({ profiles: [], shared_games_unavailable: null, main_profile: { ...main, has_pin: true } }))).not.toContain("PIN");
  });
});

describe("profile card", () => {
  const card = (profile: Profile, streaming = false, copy: ProfileCopy | null = null, playTimes: PlayTimesSnapshot | null = null) =>
    renderToStaticMarkup(
      <ProfileCard
        profile={profile}
        profiles={fixture.profiles}
        clients={paired}
        copy={copy}
        playTimes={playTimes}
        streaming={streaming}
        navigate={() => {}}
        onDevices={() => {}}
        onEdit={() => {}}
        onPin={() => {}}
        onCopy={() => {}}
        onStopCopy={() => {}}
        onReset={() => {}}
        onDelete={() => {}}
      />,
    );
  const disabled = (html: string) =>
    [...html.matchAll(/<button([^>]*)>(.*?)<\/button>/g)].filter(([, attributes]) => attributes.includes("disabled=")).map(([, , content]) => text(content));

  it("says whether it asks for a PIN, and lets the operator set or change it", () => {
    expect(alex.has_pin).toBe(true);
    expect(text(card(alex))).toMatch(/AlexPIN.*Change PIN/);
    expect(text(card(sam))).toContain("Set PIN");
    expect(text(card(sam))).not.toMatch(/SamPIN|Change PIN/);
    // Also while it is played: the session that runs is not asked.
    expect(disabled(card(alex))).not.toContain("Change PIN");
  });

  it("shows its devices, games and space", () => {
    const shown = text(card(alex));
    expect(shown).toContain("Handheld");
    expect(shown).toContain("TV");
    expect(shown).toContain("All of this PC's installed games");
    expect(shown).toContain("Sees only its own");
    expect(shown).toContain("6.0 GiB");
    expect(text(card(sam))).toContain("2 chosen games");
    expect(text(card(sam))).toContain("None yet");
  });

  it("shows a mark if it empties itself, and nothing about that otherwise", () => {
    expect(text(card({ ...sam, empties_itself: true }))).toMatch(/After each use\s*Empties itself/);
    for (const profile of [alex, family, sam]) expect(text(card(profile))).not.toContain("After each use");
  });

  it("shows how long it was played, and what", () => {
    const hour = 3_600_000;
    const times: PlayTimesSnapshot = {
      recent_days: 7,
      days: 30,
      profiles: [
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
    const reset = (games: boolean) => text(renderToStaticMarkup(<ResetText profile={alex} games={games} onGames={() => {}} />));
    expect(reset(false)).toContain("Deleted: the Steam sign-in, all settings and all saves (5.0 GiB)");
    expect(reset(false)).toContain("the games it installed and this PC's own games");
    expect(reset(false)).toContain("Also delete the games and updates it downloaded (1.0 GiB)");
    expect(reset(true)).not.toContain("the games it installed and");
    expect(reset(true)).toContain("Kept: the profile, its devices, the play times on its card and this PC's own games.");
  });

  it("a copy says what it takes and whose sign-in it has", () => {
    const shown = (profile: Profile, reset = false, streaming = false) =>
      text(renderToStaticMarkup(<CopyText profile={profile} streaming={streaming} reset={reset} onReset={() => {}} />));
    expect(shown(alex)).toContain("Space: Up to 6.0 GiB.");
    expect(shown(alex)).toContain("signed in with the same Steam account, and Steam may ask to sign in again");
    expect(shown(alex, true)).toContain("Space: Up to 1.0 GiB.");
    expect(shown(alex, true)).toContain("The person signs in to Steam in the copy.");
    expect(shown(alex, true)).toContain("For somebody you do not know, make a new profile instead.");
    expect(shown(sam)).toContain("Space: Usually none.");
    expect(shown({ ...sam, empties_itself: true })).toContain("It empties itself after each use, too.");
    expect(shown(sam)).not.toContain("empties itself");
    expect(shown(family)).toContain("Space: Measuring…");
    expect(shown(family, false, true)).toContain("It is measured when nothing streams.");
  });

  const remove = (profile: Profile, clients: PairedClient[]) => text(renderToStaticMarkup(<DeleteText profile={profile} clients={clients} />));

  it("a delete names the devices that get the Main profile", () => {
    const shown = remove(alex, [device("Handheld", "ab", ["alex"]), device("TV", "cd", ["alex", "sam"])]);
    expect(shown).toContain("(6.0 GiB)");
    expect(shown).toContain("This PC's own games and saves stay.");
    expect(shown).toContain("Handheld has no other profile, so it gets the Main profile, with this PC's own Steam and other applications, and Desktop Mode.");
    expect(shown).toContain("first give it another profile");
    expect(remove(alex, [device("Handheld", "ab", ["alex"], false)])).toContain("with this PC's own Steam and other applications.");
    expect(remove(sam, [])).not.toContain("Main profile");
  });
});
