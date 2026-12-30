import { HOST_CONSOLE, NO_CONSOLE, type Console, type ConsolePlayTime, type ConsoleSizes, type ConsolesSnapshot, type PairedClient, type PlayTimesSnapshot, type SessionConsole } from "../api/types";
import { bytes, fingerprint } from "../util/format";

/// What the interface calls this PC's own account, with its own Steam, among the consoles.
export const MAIN_CONSOLE = "Main console";

/// Colors that people can tell apart, on light and on dark pages.
export const COLORS: { value: string; name: string }[] = [
  { value: "#3f7fd0", name: "Blue" },
  { value: "#d05a3f", name: "Red" },
  { value: "#3f9a5f", name: "Green" },
  { value: "#d09a2f", name: "Yellow" },
  { value: "#8a5fd0", name: "Purple" },
  { value: "#c8508f", name: "Pink" },
  { value: "#2f9aa0", name: "Teal" },
  { value: "#7a7f8c", name: "Gray" },
];

/// The color for a new console: the first that no other one has, or else `otherwise`.
export function freeColor(consoles: Pick<Console, "color">[], otherwise: string = COLORS[0].value): string {
  const taken = new Set(consoles.map((console) => console.color));
  return COLORS.find(({ value }) => !taken.has(value))?.value ?? otherwise;
}

/// Black or white, whichever is easier to read on `color`.
export function textOn(color: string): string {
  const [red, green, blue] = [1, 3, 5].map((at) => {
    const part = parseInt(color.slice(at, at + 2), 16) / 255;
    return part <= 0.04045 ? part / 12.92 : ((part + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * red + 0.7152 * green + 0.0722 * blue > 0.179 ? "#000000" : "#ffffff";
}

/// The name to show. After a backup was restored two consoles can have the same one; then their
/// ids, which never change, tell them apart.
export function consoleLabel(console: SessionConsole, consoles: SessionConsole[] = []): string {
  const name = console.name.toLowerCase();
  const shared = consoles.some((other) => other.id !== console.id && other.name.toLowerCase() === name);
  return shared ? `${console.name} (${console.id})` : console.name;
}

/// The name for an id in a device's settings. A restored backup may name a console that this PC
/// does not have.
export function labelOf(id: string, consoles: Console[]): string {
  if (id === HOST_CONSOLE) return MAIN_CONSOLE;
  const console = consoles.find((candidate) => candidate.id === id);
  return console ? consoleLabel(console, consoles) : `${id} (not on this PC)`;
}

/// Whether an icon is an uploaded picture and not a built-in one.
export function isPicture(icon: string | undefined): icon is string {
  return icon?.startsWith("picture:") ?? false;
}

/// The longest name, in characters.
export const MAX_NAME = 40;

/// Why a console cannot get the name, or null. `others` are the consoles besides it.
export function nameProblem(name: string, others: Pick<Console, "name">[]): string | null {
  const wanted = name.trim().toLowerCase();
  if (wanted === "") return "Enter a name.";
  return wanted === MAIN_CONSOLE.toLowerCase() || others.some((console) => console.name.toLowerCase() === wanted) ? "Another console has this name." : null;
}

/// The name to suggest for a copy: "Alex copy", or "Alex copy 2" when there is one.
export function copyName(name: string, consoles: Pick<Console, "name">[]): string {
  for (let number = 1; ; number++) {
    const ending = number === 1 ? " copy" : ` copy ${number}`;
    const copy = [...name].slice(0, MAX_NAME - ending.length).join("").trimEnd() + ending;
    if (nameProblem(copy, consoles) === null) return copy;
  }
}

/// Less than Steam's own files: what Pyroshine puts in a home folder before its first start, or
/// after a reset.
const BARE = 50 * 2 ** 20;

/// How much space a console uses.
export function sizeText(sizes: ConsoleSizes): string {
  const total = sizes.home_bytes + sizes.games_bytes;
  if (total < BARE) return "Nothing yet. Steam takes about 4 GB after its first start.";
  const own = `${bytes(sizes.home_bytes)} of Steam, settings and saves`;
  const games = `${bytes(sizes.games_bytes)} of games`;
  if (sizes.games_bytes === 0) return own;
  return sizes.home_bytes < BARE ? games : `${bytes(total)}: ${own}, ${games}`;
}

/// "45 min", "3 h 20 min", "31 h": in hours, however many days they fill, and never broken over two lines.
export function playTime(ms: number): string {
  const minutes = Math.floor(ms / 60_000);
  const [hours, rest] = [Math.floor(minutes / 60), minutes % 60];
  return [hours > 0 && `${hours} h`, (rest > 0 || hours === 0) && `${rest} min`].filter(Boolean).join(" ").replaceAll(" ", "\u00a0");
}

/// How long a console was played in each of the two periods, which are one if the history keeps too little.
export function playedTexts({ recent_ms, played_ms }: ConsolePlayTime, { recent_days, days }: PlayTimesSnapshot): string[] {
  const text = (ms: number, count: number) => `${playTime(ms)} in the last ${count === 1 ? "day" : `${count} days`}`;
  const recent = recent_days < days && recent_ms >= 60_000 ? [text(recent_ms, recent_days)] : [];
  return [...recent, text(played_ms, days)];
}

type Device = { label: string | null; fingerprint: string };

/// What to call a device. Without a name, or if another one of `devices` has the same, a part of its
/// fingerprint tells it apart.
export function deviceName(device: Device, devices: Device[] = []): string {
  const name = device.label ?? "Unnamed device";
  const shared = devices.some((other) => other.fingerprint !== device.fingerprint && other.label?.toLowerCase() === device.label?.toLowerCase());
  return shared ? `${name} (${fingerprint(device.fingerprint.slice(0, 8))})` : name;
}

/// "A", "A and B", "A, B and C".
export function list(names: string[]): string {
  return names.length < 2 ? names.join("") : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
}

/// Whether the device is assigned to the console, or with `HOST_CONSOLE` to the Main console. One that is
/// assigned to nothing has the Main console without that.
export function isAssigned({ settings }: PairedClient, id: string): boolean {
  return settings.console_choices.includes(id);
}

export function hasMainConsole(client: PairedClient): boolean {
  return client.settings.console_choices.length === 0 || isAssigned(client, HOST_CONSOLE);
}

/// It is offered nothing at all, not even the Main console.
export function hasNothing(client: PairedClient): boolean {
  return isAssigned(client, NO_CONSOLE);
}

/// Of a session whose application does not run yet, because its player chooses the console in the stream.
export const CHOOSING = "Choosing a console";

/// The ids and names of a device's consoles, the Main console first.
export function namedConsolesOf(client: PairedClient, consoles: Console[]): { id: string; label: string }[] {
  const others = client.settings.console_choices.filter((id) => id !== HOST_CONSOLE && id !== NO_CONSOLE);
  const named = others.map((id) => ({ id, label: labelOf(id, consoles) })).sort((a, b) => a.label.localeCompare(b.label));
  return [...(hasMainConsole(client) ? [{ id: HOST_CONSOLE, label: MAIN_CONSOLE }] : []), ...named];
}

/// What the badge of a console shows. Without the console, or before they arrive, its letter.
export function faceOf(id: string, snapshot: ConsolesSnapshot | null): Pick<Console, "name" | "color" | "icon"> {
  if (id === HOST_CONSOLE) return { name: MAIN_CONSOLE, color: null, icon: snapshot?.main_console?.icon };
  return snapshot?.consoles.find((console) => console.id === id) ?? { name: id, color: null };
}

/// Only the names.
export function consolesOf(client: PairedClient, consoles: Console[]): string[] {
  return namedConsolesOf(client, consoles).map(({ label }) => label);
}

/// What these devices get or lose with the Main console.
export function comesWithMain(clients: PairedClient[]): string {
  const allowed = clients.filter(({ settings }) => settings.desktop_mode).length;
  const always = "this PC's own Steam and other applications";
  if (allowed === 0) return always;
  return `${always}, and Desktop Mode${allowed < clients.length ? " where it is on" : ""}`;
}

/// The devices of a console that have the Main console again once it is deleted: they are assigned to no other one.
export function backToMain(console: Console, clients: PairedClient[]): PairedClient[] {
  return clients.filter((client) => isOnly(client, console.id));
}

/// Whether the device is assigned to this console and to no other.
function isOnly({ settings: { console_choices } }: PairedClient, id: string): boolean {
  return console_choices.length === 1 && console_choices[0] === id;
}

/// Whether a device has the Main console because it has no other one. Only giving it another one takes that away.
export function needsMain(client: PairedClient): boolean {
  return client.settings.console_choices.length === 0 || isOnly(client, HOST_CONSOLE);
}

/// What a device notices of the Main console when it is given the console `id` (`wanted`) or loses it; null for nothing.
/// - `replaced`: its first console takes the place of the Main console
/// - `kept`: it gets its first console beside the Main console
/// - `returned`: it loses its last console, and has the Main console instead
/// - `given`, `taken`: the Main console itself
export type MainChange = "replaced" | "kept" | "returned" | "given" | "taken";

export function mainChange(client: PairedClient, id: string, wanted: boolean, keepMain: boolean): MainChange | null {
  if (isAssigned(client, id) === wanted) return null;
  if (id === HOST_CONSOLE) return needsMain(client) ? null : wanted ? "given" : "taken";
  if (!wanted) return isOnly(client, id) ? "returned" : null;
  if (!needsMain(client)) return null;
  return keepMain || isAssigned(client, HOST_CONSOLE) ? "kept" : "replaced";
}

/// What to send so that the devices in `wanted` get the console `id` or lose it, in this order. Each request names every
/// device that is to have its console. Who has the Main console by default is not named for it, except
/// those in `keepMain`, which would lose it with their first console. Theirs comes first, so that they have it all the time.
export function assignments(id: string, clients: PairedClient[], wanted: ReadonlyMap<string, boolean>, keepMain: ReadonlySet<string>): { id: string; clients: string[] }[] {
  const prints = (devices: PairedClient[]) => devices.map((client) => client.fingerprint);
  const chosen = clients.filter((client) => (id === HOST_CONSOLE && needsMain(client) ? undefined : wanted.get(client.fingerprint)) ?? isAssigned(client, id));
  const request = { id, clients: prints(chosen) };
  const kept = chosen.filter((client) => id !== HOST_CONSOLE && client.settings.console_choices.length === 0 && keepMain.has(client.fingerprint));
  if (kept.length === 0) return [request];
  return [{ id: HOST_CONSOLE, clients: prints(clients.filter((client) => isAssigned(client, HOST_CONSOLE) || kept.includes(client))) }, request];
}
