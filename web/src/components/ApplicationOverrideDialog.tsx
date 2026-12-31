// Sparse discovered-application settings: never copy an inherited value into
// the configuration merely because the operator opened the editor.
import { useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Dialog from "@mui/material/Dialog";
import DialogActions from "@mui/material/DialogActions";
import DialogContent from "@mui/material/DialogContent";
import DialogTitle from "@mui/material/DialogTitle";
import Divider from "@mui/material/Divider";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import type { FieldSpec } from "../api/types";
import type { Item } from "../state/applications";
import { FieldControl, FieldRow } from "./fields";

const CLEARABLE = new Set([
  "working_directory", "boxart", "output_scale", "stdout", "stderr", "profile",
  "frame_limit_mode", "frame_limit_fps", "frame_limit_method",
]);
const HOOKS = new Set(["pre_command", "post_command", "prep_command"]);
type Policy = "inherit" | "set" | "clear";
const clearFields = (item: Item): string[] => (item.clear as string[] | undefined) ?? [];

export function overridePolicy(item: Item, path: string): Policy {
  if (clearFields(item).includes(path)) return "clear";
  return Object.hasOwn(item, path) ? "set" : "inherit";
}

export function withOverridePolicy(item: Item, field: FieldSpec, policy: Policy): Item {
  const next = { ...item };
  const clear = clearFields(item).filter((path) => path !== field.path);
  if (policy === "clear" && CLEARABLE.has(field.path)) clear.push(field.path);
  if (clear.length) next.clear = clear;
  else delete next.clear;
  if (policy === "set") {
    if (!Object.hasOwn(item, field.path)) {
      next[field.path] = field.kind.type === "bool" ? false : field.kind.type === "command" ? [] : null;
    }
  } else delete next[field.path];
  return next;
}

export function withHookMode(item: Item, path: string, mode: string): Item {
  const next = { ...item };
  if (mode === "inherit") {
    delete next[`${path}_mode`];
    delete next[path];
  } else next[`${path}_mode`] = mode;
  return next;
}

/// An override that sets a choice cannot leave it open: that is what Inherit and Clear are for.
function withoutUnset(field: FieldSpec): FieldSpec {
  if (field.kind.type === "choice") return { ...field, kind: { ...field.kind, unset_label: null } };
  if (field.path === "profile" && field.kind.type === "text") return { ...field, kind: { ...field.kind, optional: false } };
  return field;
}

/// The prep editor represents an unfilled single executable row as [""];
/// normalize just that no-op, never remove real empty argv arguments.
export function overrideForSave(item: Item): Item {
  const next = { ...item };
  if (Array.isArray(next.prep_command)) {
    const side = (argv: unknown) => Array.isArray(argv) && argv.length === 1 && argv[0] === "" ? [] : argv ?? [];
    next.prep_command = next.prep_command.map((pair) => ({ ...pair, do: side(pair.do), undo: side(pair.undo) }));
  }
  return next;
}

export function ApplicationOverrideDialog({ title, fields, initial, busy, error, onSave, onClose, onReset }: {
  title: string;
  fields: FieldSpec[];
  initial: Item;
  busy: boolean;
  error: string | null;
  onSave: (item: Item) => void;
  onClose: () => void;
  onReset?: () => void;
}) {
  const [item, setItem] = useState(initial);
  const [tried, setTried] = useState(false);
  const invalid = fields.filter((field) => {
    if (field.path === "key" || HOOKS.has(field.path) || field.path.endsWith("_command_mode") ||
      ["clear", "env", "env_remove"].includes(field.path)) return false;
    if (overridePolicy(item, field.path) !== "set") return false;
    const value = item[field.path];
    if (field.path === "command") {
      return !Array.isArray(value) || (!String(value[0] ?? "").trim() && !(value.length === 0 && item.mode === "desktop"));
    }
    return value == null || (typeof value === "string" && value.trim() === "");
  });
  const set = (path: string, value: unknown) => setItem((current) => ({ ...current, [path]: value }));
  const visible = fields.filter((field) => field.path !== "key" && field.path !== "clear" && !field.path.endsWith("_command_mode"));
  return (
    <Dialog open onClose={busy ? undefined : onClose} maxWidth="md" fullWidth>
      <DialogTitle>Overrides: {title}</DialogTitle>
      <DialogContent dividers>
        <Typography variant="body2" sx={{ fontFamily: "monospace", overflowWrap: "anywhere", mb: 1 }}>{String(initial.key)}</Typography>
        <Alert severity="info" sx={{ mb: 2 }}>
          Inherited settings follow the scanner and discovery metadata. Set changes only this application;
          Clear removes an inherited optional value. Changes apply after restarting Pyroshine.
        </Alert>
        {error && <Alert severity="error" sx={{ mb: 2, overflowWrap: "anywhere" }}>{error}</Alert>}
        {visible.map((field, index) => {
          const path = field.path;
          const modeField = HOOKS.has(path) ? fields.find((candidate) => candidate.path === `${path}_mode`) : undefined;
          const policy = overridePolicy(item, path);
          const env = path === "env" || path === "env_remove";
          return (
            <Box key={path}>
              {index > 0 && <Divider />}
              <FieldRow spec={field}>
                <Stack sx={{ gap: 1, minWidth: 0 }}>
                  {modeField ? (
                    <>
                      <FieldControl spec={modeField} value={item[modeField.path] ?? "inherit"} disabled={busy}
                        onChange={(value) => setItem((current) => withHookMode(current, path, String(value)))} />
                      {(item[modeField.path] === "append" || item[modeField.path] === "replace") &&
                        <FieldControl spec={field} value={item[path] ?? []} disabled={busy} onChange={(value) => set(path, value)} />}
                    </>
                  ) : env ? (
                    <FieldControl spec={field} value={item[path] ?? null} disabled={busy} onChange={(value) => {
                      setItem((current) => {
                        const next = { ...current };
                        if (value == null) delete next[path];
                        else next[path] = value;
                        return next;
                      });
                    }} />
                  ) : (
                    <>
                      <TextField select value={policy} disabled={busy}
                        slotProps={{ htmlInput: { "aria-label": `${field.label} policy` } }}
                        onChange={(event) => setItem((current) => withOverridePolicy(current, field, event.target.value as Policy))}>
                        <MenuItem value="inherit">Inherit</MenuItem>
                        <MenuItem value="set">Set</MenuItem>
                        {CLEARABLE.has(path) && <MenuItem value="clear">Clear inherited value</MenuItem>}
                      </TextField>
                      {policy === "set" && <FieldControl spec={withoutUnset(field)} value={item[path] ?? null} disabled={busy}
                        error={tried && invalid.includes(field) ? "Enter an explicit value or select Inherit" : undefined}
                        onChange={(value) => set(path, value)} />}
                    </>
                  )}
                </Stack>
              </FieldRow>
            </Box>
          );
        })}
      </DialogContent>
      <DialogActions sx={{ px: 3, py: 2, justifyContent: "space-between" }}>
        <Box>{onReset && <Button color="warning" disabled={busy} onClick={onReset}>Reset overrides</Button>}</Box>
        <Stack direction="row" sx={{ gap: 1, alignItems: "center" }}>
          {tried && invalid.length > 0 && <Alert severity="error">Missing: {invalid.map((field) => field.label).join(", ")}</Alert>}
          <Button disabled={busy} onClick={onClose}>Cancel</Button>
          <Button variant="contained" disabled={busy} onClick={() => {
            setTried(true);
            if (invalid.length === 0) onSave(overrideForSave(item));
          }}>Save</Button>
        </Stack>
      </DialogActions>
    </Dialog>
  );
}
