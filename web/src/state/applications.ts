// The configuration the Applications page edits: static `[[application]]`
// entries, `[[application_scanner]]` entries and the discovery options
// (`[library]`). Saves go through the same validation and revision check as
// the settings page; like every setting they apply after a restart.

import { useCallback, useEffect, useState } from "react";
import { api, errorKind, errorMessage } from "../api/client";
import type { ConfigDocument, ConfigSchema, FieldSpec, LibraryApplication, LibrarySource, ScannerVariant } from "../api/types";
import { getPath, normalize, setPath } from "../config/draft";
import { useDaemon } from "./daemon";

export type Item = Record<string, unknown>;

export interface LibraryConfig {
  /// False until the configuration has loaded.
  ready: boolean;
  /// Settings of one static application.
  applicationFields: FieldSpec[];
  applications: Item[];
  overrideFields: FieldSpec[];
  overrides: Item[];
  scannerVariants: ScannerVariant[];
  scanners: Item[];
  /// Discovery options beside the scanners (automatic updates).
  discoveryFields: FieldSpec[];
  /// The saved value of a setting.
  value: (path: string) => unknown;
  writable: boolean;
  readOnlyReason: string | null;
  /// Saved changes wait for a restart.
  restartRequired: boolean;
  error: string | null;
  /// Static applications.
  saveApplications: (items: Item[]) => Promise<void>;
  saveOverrides: (items: Item[]) => Promise<void>;
  saveScanners: (items: Item[]) => Promise<void>;
  /// Set settings by path and save the file. Rejects with the reason.
  save: (changes: Record<string, unknown>) => Promise<void>;
}

/// The configuration entry behind a manual library entry (`manual:<index>`),
/// confirmed by its title: the file may have changed since the server started.
export function configIndex(application: LibraryApplication, items: Item[]): number | null {
  const index = Number(application.key.replace(/^manual:/, ""));
  if (Number.isInteger(index) && items[index]?.title === application.title) return index;
  const byTitle = items.findIndex((item) => item.title === application.title);
  return byTitle >= 0 ? byTitle : null;
}

// A saved scanner entry can contain just its key after every field returns to Inherit.
export function hasDiscoveredOverrides(item: Item): boolean {
  return Object.entries(item).some(([path, value]) => {
    if (path === "key" || value == null) return false;
    if (["pre_command_mode", "post_command_mode", "prep_command_mode"].includes(path)) return value !== "inherit";
    if (Array.isArray(value)) return path === "command" || value.length > 0;
    if (typeof value === "object") return Object.keys(value).length > 0;
    return true;
  });
}

// Only manual settings that inherit from a global policy are overrides.
// Match through the editor's lookup in case the saved list was reordered.
export function libraryOverrideKeys(catalog: LibraryApplication[], applications: Item[], overrides: Item[]): Set<string> {
  const keys = new Set(overrides.filter(hasDiscoveredOverrides).map((item) => String(item.key)));
  for (const app of catalog) {
    if (!app.manual) continue;
    const index = configIndex(app, applications);
    if (index === null) continue;
    const item = applications[index];
    if (Object.entries(item).some(([path, value]) =>
      value != null && value !== "" && value !== false && /^(gamepad_|touchpad_|frame_limit_|stream_)/.test(path)
    )) keys.add(app.key);
  }
  return keys;
}

/// The configuration entry behind a running scanner, confirmed by its type.
export function scannerIndex(source: LibrarySource, items: Item[]): number | null {
  if (items[source.scanner]?.type === source.kind) return source.scanner;
  const ofKind = items.flatMap((item, index) => (item.type === source.kind ? [index] : []));
  return ofKind.length === 1 ? ofKind[0] : null;
}

export function useLibraryConfig(): LibraryConfig {
  const daemon = useDaemon();
  const [loaded, setLoaded] = useState<{ document: ConfigDocument; schema: ConfigSchema } | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setLoaded(await api.loadConfig());
      setError(null);
    } catch (failure) {
      setError(errorMessage(failure));
    }
  }, []);

  // Reload when the server comes (back), restarts or the file is saved elsewhere.
  const startedAt = daemon.server?.started_at_ms;
  useEffect(() => {
    if (daemon.connected) void load();
  }, [daemon.connected, startedAt, daemon.configRevision, load]);

  const fields = loaded?.schema.fields ?? [];
  const applicationsField = fields.find((field) => field.path === "application" && field.kind.type === "applications");
  const overridesField = fields.find((field) => field.path === "application_override" && field.kind.type === "applications");
  const scannersField = fields.find((field) => field.kind.type === "scanners");
  const values = loaded?.document.values;
  const list = (field: FieldSpec | undefined) => ((field && values ? getPath(values, field.path) : undefined) as Item[] | undefined) ?? [];

  const withControllerInheritance = (fields: FieldSpec[]) => fields.map((field) => {
    if (!field.path.startsWith("gamepad_") && !field.path.startsWith("touchpad_")) return field;
    const key = field.path.replace(/^gamepad_/, "");
    if (!loaded) return field;
    const path = `stream.control.gamepad.${key}`;
    const value = getPath(loaded.document.values, path) ?? getPath(loaded.document.defaults, path);
    if (value == null) return field;
    const kind = field.kind;
    const label = kind.type === "choice" ? kind.options.find((option) => option.value === value)?.label : undefined;
    const configured = label ?? (key === "touchpad_sensitivity" ? `${value}%` : String(value));
    return { ...field, help: `${field.help} Saved global setting: ${configured}.` };
  });

  const save = useCallback(
    async (changes: Record<string, unknown>) => {
      if (!loaded) throw new Error("The configuration is not loaded yet.");
      let next = structuredClone(loaded.document.values);
      for (const [path, value] of Object.entries(changes)) next = setPath(next, path, value);
      // Normalize only the edited lists, not other entries containing intentional empty arguments.
      next = normalize(next, loaded.schema.fields.filter((field) => Object.hasOwn(changes, field.path)));
      const report = await api.validateConfig(next);
      if (!report.valid) throw new Error(report.issues.map((issue) => issue.message).join(" "));
      try {
        const saved = await api.saveConfig(next, loaded.document.revision);
        setLoaded((current) => current?.document.revision === loaded.document.revision ? {
          ...current,
          document: {
            ...current.document,
            values: next,
            revision: saved.revision,
            restart_required: saved.restart_required,
          },
        } : current);
      } catch (failure) {
        if (errorKind(failure) === "conflict") {
          await load();
          throw new Error("The configuration file changed and was reloaded. Check your change and save again.");
        }
        throw failure;
      }
      await load();
    },
    [loaded, load],
  );

  return {
    ready: loaded !== null && applicationsField !== undefined && scannersField !== undefined,
    applicationFields: applicationsField?.kind.type === "applications" ? withControllerInheritance(applicationsField.kind.item) : [],
    applications: list(applicationsField),
    overrideFields: overridesField?.kind.type === "applications" ? withControllerInheritance(overridesField.kind.item) : [],
    overrides: list(overridesField),
    scannerVariants: scannersField?.kind.type === "scanners" ? scannersField.kind.variants : [],
    scanners: list(scannersField),
    discoveryFields: scannersField ? fields.filter((field) => field.section === scannersField.section && field !== scannersField) : [],
    value: (path) => (values ? getPath(values, path) : undefined),
    writable: loaded?.document.writable ?? false,
    readOnlyReason: loaded?.document.read_only_reason ?? null,
    restartRequired: loaded?.document.restart_required ?? false,
    error,
    saveApplications: (items) => save(applicationsField ? { [applicationsField.path]: items } : {}),
    saveOverrides: (items) => save(overridesField ? { [overridesField.path]: items } : {}),
    saveScanners: (items) => save(scannersField ? { [scannersField.path]: items } : {}),
    save,
  };
}
