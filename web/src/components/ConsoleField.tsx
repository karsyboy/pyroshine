// The console of an application, a launcher or an override in the configuration, by its id.

import { useState } from "react";
import MenuItem from "@mui/material/MenuItem";
import TextField from "@mui/material/TextField";
import { labelOf } from "../state/consoles";
import { useDaemon } from "../state/daemon";

export function ConsoleField({
  label,
  value,
  optional,
  onChange,
  error,
  disabled,
}: {
  label: string;
  value: string | null;
  /// Whether it may be unset.
  optional: boolean;
  onChange: (id: string | null) => void;
  error?: string;
  disabled?: boolean;
}) {
  const consoles = useDaemon().consoles?.consoles ?? [];
  // The configuration may name a console that is made only with its first start. It stays a choice
  // also after another one was tried.
  const [configured] = useState(value);
  const ids = consoles.map((console) => console.id);
  const options = [...new Set([...ids, ...[configured, value].filter((id) => id !== null && id !== "")])] as string[];
  const isNew = Boolean(value) && !ids.includes(value!);
  const help = isNew
    ? "There is no console with this ID yet. The first start makes it."
    : options.length === 0
      ? "There are no consoles yet. Make one on the Consoles page."
      : " ";
  return (
    <TextField
      select
      value={value ?? ""}
      disabled={disabled}
      error={Boolean(error)}
      helperText={error ?? help}
      onChange={(event) => onChange(event.target.value || null)}
      slotProps={{
        htmlInput: { "aria-label": label },
        select: {
          displayEmpty: true,
          renderValue: (id) => (id === "" ? (optional ? "None" : "Choose a console") : name(String(id))),
        },
      }}
    >
      {optional && <MenuItem value="">None</MenuItem>}
      {options.map((id) => (
        <MenuItem key={id} value={id}>
          {name(id)}
        </MenuItem>
      ))}
    </TextField>
  );

  function name(id: string): string {
    return ids.includes(id) ? labelOf(id, consoles) : `${id} (new)`;
  }
}
