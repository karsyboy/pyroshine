// What the settings page shows: its menu, which settings apply, and search.

import type { ConfigSchema, ConfigValues, FieldSpec, SchemaSection } from "../api/types";
import { equal, getPath } from "./draft";

/// Sections edited on another page: static applications, scanners and
/// discovery options live on the Applications page, beside what they produce.
export const ELSEWHERE = new Set(["applications", "scanners"]);

/// Sections that were merged into others; links to them still work.
const MOVED: Record<string, string> = {
  display: "video",
  keyboard: "input",
  frame_limit: "game_mode",
  sandbox: "game_mode",
  diagnostics: "history",
};

/// The sections of the page, in menu order.
export function pageSections(schema: ConfigSchema): SchemaSection[] {
  return schema.sections.filter((section) => !ELSEWHERE.has(section.id));
}

/// The section a link asks for, or the first one.
export function findSection(sections: SchemaSection[], requested: string | null | undefined): SchemaSection {
  const id = requested ? MOVED[requested] ?? requested : undefined;
  return sections.find((section) => section.id === id) ?? sections[0];
}

/// `items` split where `key` changes, which keeps their order.
export function runs<T, K>(items: T[], key: (item: T) => K): { key: K; items: T[] }[] {
  const out: { key: K; items: T[] }[] = [];
  for (const item of items) {
    const last = out.at(-1);
    if (last && last.key === key(item)) last.items.push(item);
    else out.push({ key: key(item), items: [item] });
  }
  return out;
}

/// The values a condition's path names: one, or one per entry of a list.
function conditionValues(values: ConfigValues, path: string): unknown[] {
  const [list, key] = path.split("[].");
  if (key === undefined) return [getPath(values, path)];
  const entries = getPath(values, list);
  return Array.isArray(entries) ? entries.map((entry) => getPath(entry, key)) : [];
}

/// Whether the setting has an effect with the other settings as they are.
export function applies(field: FieldSpec, values: ConfigValues): boolean {
  const matches = (condition: FieldSpec["applies_when"][number]) =>
    conditionValues(values, condition.path).some((value) => condition.values.some((wanted) => equal(value, wanted)));
  return field.applies_when_all
    ? field.applies_when.every(matches)
    : field.applies_when.length === 0 || field.applies_when.some(matches);
}

/// A value as the page shows it, or null when it is not a short one.
export function valueText(field: FieldSpec, value: unknown): string | null {
  const kind = field.kind;
  switch (kind.type) {
    case "bool":
      return value ? "On" : "Off";
    case "choice":
    case "integer_choice":
      return value == null ? kind.unset_label : kind.options.find((option) => option.value === value)?.label ?? String(value);
    case "integer":
    case "number":
      return value == null ? "unset" : kind.unit ? `${value} ${kind.unit}` : String(value);
    case "port":
      return String(value);
    case "text":
    case "path":
      return value == null || value === "" ? "empty" : String(value);
    default:
      if (value === "auto") return "Automatic";
      return Array.isArray(value) && value.length === 0 ? "empty" : null;
  }
}

/// Which choice makes a setting apply, for a setting found while it does not.
export function conditionText(field: FieldSpec, schema: ConfigSchema): string | null {
  const rules = field.applies_when_all ? field.applies_when : field.applies_when.slice(0, 1);
  const conditions = rules.flatMap((condition) => {
    const controlling = schema.fields.find((candidate) => candidate.path === condition.path);
    if (!controlling) return [];
    const values = [...new Set(condition.values.map((value) => valueText(controlling, value)))];
    return [`${controlling.label} is ${values.join(" or ")}`];
  });
  return conditions.length ? `Has no effect now. Applies when ${conditions.join(" and ")}.` : null;
}

/// Whether every word of `query` occurs in `text`.
export function matches(query: string, text: string): boolean {
  const haystack = text.toLowerCase();
  return query.toLowerCase().split(/\s+/).every((word) => haystack.includes(word));
}

function searchText(field: FieldSpec, section: SchemaSection): string {
  const options = field.kind.type === "choice" || field.kind.type === "integer_choice" ? field.kind.options.map((option) => option.label) : [];
  return [field.label, field.help, field.path, field.path.replaceAll("_", " "), field.heading ?? "", section.title, ...options].join(" ");
}

/// The page's settings that match `query`, advanced and inapplicable ones
/// included, by section in menu order.
export function searchSettings(schema: ConfigSchema, query: string): { section: SchemaSection; fields: FieldSpec[] }[] {
  return pageSections(schema)
    .map((section) => ({
      section,
      fields: schema.fields.filter((field) => field.section === section.id && matches(query, searchText(field, section))),
    }))
    .filter((result) => result.fields.length > 0);
}
