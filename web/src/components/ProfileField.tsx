// The profile of an application, a launcher or an override in the configuration, by its id.

import { useState } from "react";
import MenuItem from "@mui/material/MenuItem";
import TextField from "@mui/material/TextField";
import { labelOf } from "../state/profiles";
import { useDaemon } from "../state/daemon";

export function ProfileField({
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
  const profiles = useDaemon().profiles?.profiles ?? [];
  // The configuration may name a profile that is made only with its first start. It stays a choice
  // also after another one was tried.
  const [configured] = useState(value);
  const ids = profiles.map((profile) => profile.id);
  const options = [...new Set([...ids, ...[configured, value].filter((id) => id !== null && id !== "")])] as string[];
  const isNew = Boolean(value) && !ids.includes(value!);
  const help = isNew
    ? "There is no profile with this ID yet. The first start makes it."
    : options.length === 0
      ? "There are no profiles yet. Make one on the Profiles page."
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
          renderValue: (id) => (id === "" ? (optional ? "None" : "Choose a profile") : name(String(id))),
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
    return ids.includes(id) ? labelOf(id, profiles) : `${id} (new)`;
  }
}
