import { HOST_CONSOLE, type Console, type ConsolePlayTime, type ConsoleSizes, type PairedClient, type PlayTimesSnapshot, type SessionConsole } from "../api/types";
import { bytes } from "../util/format";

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

export function deviceName(device: { label: string | null }): string {
  return device.label ?? "Unnamed device";
}

/// "A", "A and B", "A, B and C".
export function list(names: string[]): string {
  return names.length < 2 ? names.join("") : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
}

/// The devices of a console that have the Main console again once it is deleted: they are assigned to no other one.
export function backToMain(console: Console, clients: PairedClient[]): PairedClient[] {
  return clients.filter(({ settings: { console_choices } }) => console_choices.length === 1 && console_choices[0] === console.id);
}
