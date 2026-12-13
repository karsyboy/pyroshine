import { describe, expect, it } from "vitest";
import fixture from "../api/schema.fixture.json";
import type { ConfigSchema, FieldSpec } from "../api/types";
import { normalize } from "../config/draft";
import { overrideForSave, overridePolicy, withHookMode, withOverridePolicy } from "./ApplicationOverrideDialog";

const schema = fixture.schema as ConfigSchema;
const kind = schema.fields.find((field) => field.path === "application_override")!.kind;
const fields = kind.type === "applications" ? kind.item : [];
const field = (path: string): FieldSpec => fields.find((candidate) => candidate.path === path)!;

describe("discovered override draft", () => {
  it("distinguishes inherited, explicit false/zero and clear without copying scanner defaults", () => {
    const item = { key: "lutris:game", host_gamepads: false, launch_timeout_secs: 0 };
    expect(overridePolicy(item, "host_gamepads")).toBe("set");
    expect(overridePolicy(item, "launch_timeout_secs")).toBe("set");
    expect(overridePolicy(item, "profile")).toBe("inherit");
    const clear = withOverridePolicy(item, field("profile"), "clear");
    expect(clear).toEqual({ ...item, clear: ["profile"] });
    expect(overridePolicy(clear, "profile")).toBe("clear");
    expect(withOverridePolicy(clear, field("profile"), "inherit")).toEqual(item);
    expect(withOverridePolicy(clear, field("profile"), "set")).toEqual({ ...item, profile: null });
    expect(withOverridePolicy(item, field("host_gamepads"), "inherit")).toEqual({ key: item.key, launch_timeout_secs: 0 });
  });

  it("keeps empty replace distinct from inherit and keeps real empty arguments", () => {
    const original = { key: "lutris:game" };
    const replace = withHookMode(original, "pre_command", "replace");
    expect(replace).toEqual({ ...original, pre_command_mode: "replace" });
    expect(withHookMode({ ...replace, pre_command: [["true"]] }, "pre_command", "inherit")).toEqual(original);
    const item = { ...original, command: ["game", ""], prep_command_mode: "append", prep_command: [{ do: [""], undo: ["true", ""] }] };
    expect(overrideForSave(item)).toEqual({ ...item, prep_command: [{ do: [], undo: ["true", ""] }] });
    const values = { application_override: [item] };
    expect(normalize(values, schema.fields)).toEqual(values);
  });
});
