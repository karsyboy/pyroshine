// One control per schema field kind. Values are the daemon's typed JSON:
// `null` for an unset optional setting.

import Autocomplete from "@mui/material/Autocomplete";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Chip from "@mui/material/Chip";
import FormControlLabel from "@mui/material/FormControlLabel";
import FormHelperText from "@mui/material/FormHelperText";
import IconButton from "@mui/material/IconButton";
import InputAdornment from "@mui/material/InputAdornment";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
import Tooltip from "@mui/material/Tooltip";
import Typography from "@mui/material/Typography";
import Add from "@mui/icons-material/Add";
import Close from "@mui/icons-material/Close";
import FolderOutlined from "@mui/icons-material/FolderOutlined";
import WarningAmber from "@mui/icons-material/WarningAmber";
import { useEffect, useState, type ReactNode } from "react";
import type { FieldSpec } from "../api/types";
import { useDaemon } from "../state/daemon";
import { fingerprint } from "../util/format";

export interface ControlProps {
  spec: FieldSpec;
  value: unknown;
  onChange: (value: unknown) => void;
  error?: string;
  disabled?: boolean;
}

function NumberControl({ spec, value, onChange, error, disabled }: ControlProps) {
  const kind = spec.kind;
  const [text, setText] = useState(value == null ? "" : String(value));
  const [lastValue, setLastValue] = useState(value);
  if (value !== lastValue) {
    setLastValue(value);
    setText(value == null ? "" : String(value));
  }
  const bounds = kind.type === "port" ? { min: 1, max: 65535 } : kind.type === "integer" || kind.type === "number" ? kind : null;
  const integer = kind.type !== "number";
  const optional = (kind.type === "integer" || kind.type === "number") && kind.optional;
  const unit = kind.type === "integer" || kind.type === "number" ? kind.unit : null;
  const parsed = text.trim() === "" ? null : Number(text);
  const invalid =
    (parsed === null && !optional) ||
    (parsed !== null && (!Number.isFinite(parsed) || (integer && !Number.isInteger(parsed)) || (bounds && (parsed < bounds.min || parsed > bounds.max))));
  return (
    <TextField
      value={text}
      disabled={disabled}
      type="number"
      error={Boolean(error) || Boolean(invalid)}
      helperText={error ?? (invalid ? (bounds ? `Between ${bounds.min} and ${bounds.max}` : "Enter a number") : optional ? "Leave empty for the default" : " ")}
      onChange={(event) => {
        setText(event.target.value);
        const next = event.target.value.trim() === "" ? null : Number(event.target.value);
        if (next === null) {
          if (optional) onChange(null);
        } else if (Number.isFinite(next)) {
          onChange(next);
        }
      }}
      slotProps={{
        htmlInput: {
          min: bounds?.min,
          max: bounds?.max,
          step: kind.type === "number" ? kind.step : 1,
          "aria-label": spec.label,
        },
        input: unit ? { endAdornment: <InputAdornment position="end">{unit}</InputAdornment> } : undefined,
      }}
    />
  );
}

/// Arguments of one command, one per row: what systemd executes verbatim.
export function CommandEditor({
  value,
  onChange,
  disabled,
  placeholders = [],
  label = "Command",
}: {
  value: string[];
  onChange: (value: string[]) => void;
  disabled?: boolean;
  placeholders?: string[];
  label?: string;
}) {
  const args = value.length === 0 ? [""] : value;
  const set = (index: number, text: string) => onChange(args.map((arg, i) => (i === index ? text : arg)));
  return (
    <Stack sx={{ gap: 1 }}>
      {args.map((arg, index) => (
        <Stack key={index} direction="row" sx={{ gap: 1, alignItems: "center" }}>
          <TextField
            value={arg}
            disabled={disabled}
            placeholder={index === 0 ? "/usr/bin/program" : "argument"}
            onChange={(event) => set(index, event.target.value)}
            slotProps={{
              htmlInput: { "aria-label": index === 0 ? `${label}: executable` : `${label}: argument ${index}`, spellCheck: false },
              input: {
                startAdornment: (
                  <InputAdornment position="start">
                    <Typography variant="caption" color="text.secondary" sx={{ width: 28 }}>
                      {index === 0 ? "exec" : `$${index}`}
                    </Typography>
                  </InputAdornment>
                ),
              },
            }}
            sx={{ "& input": { fontFamily: "monospace", fontSize: 13 } }}
          />
          <IconButton
            size="small"
            aria-label="Remove argument"
            disabled={disabled || args.length === 1}
            onClick={() => onChange(args.filter((_, i) => i !== index))}
          >
            <Close fontSize="small" />
          </IconButton>
        </Stack>
      ))}
      <Stack direction="row" sx={{ gap: 1, alignItems: "center", flexWrap: "wrap" }}>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => onChange([...args, ""])}>
          Add argument
        </Button>
        {placeholders.map((placeholder) => (
          <Tooltip key={placeholder} title="Replaced for each discovered application">
            <Chip size="small" variant="outlined" label={placeholder} sx={{ fontFamily: "monospace" }} />
          </Tooltip>
        ))}
      </Stack>
    </Stack>
  );
}

function CommandListEditor({ value, onChange, disabled }: { value: string[][]; onChange: (value: string[][]) => void; disabled?: boolean }) {
  return (
    <Stack sx={{ gap: 1.5 }}>
      {value.map((command, index) => (
        <Box key={index} sx={{ border: 1, borderColor: "divider", borderRadius: 2, p: 1.5 }}>
          <Stack direction="row" sx={{ justifyContent: "space-between", alignItems: "center", mb: 1 }}>
            <Typography variant="caption" color="text.secondary">
              Command {index + 1}
            </Typography>
            <IconButton size="small" aria-label="Remove command" disabled={disabled} onClick={() => onChange(value.filter((_, i) => i !== index))}>
              <Close fontSize="small" />
            </IconButton>
          </Stack>
          <CommandEditor value={command} disabled={disabled} label={`Command ${index + 1}`} onChange={(next) => onChange(value.map((c, i) => (i === index ? next : c)))} />
        </Box>
      ))}
      <Box>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => onChange([...value, [""]])}>
          Add command
        </Button>
      </Box>
    </Stack>
  );
}

type PrepCommand = { do: string[]; undo: string[] };

function PrepCommandListEditor({ value, onChange, disabled }: { value: PrepCommand[]; onChange: (value: PrepCommand[]) => void; disabled?: boolean }) {
  const set = (index: number, phase: keyof PrepCommand, command: string[]) =>
    onChange(value.map((pair, i) => i === index ? { ...pair, [phase]: command } : pair));
  const reorder = (index: number, offset: number) => {
    const next = [...value];
    [next[index], next[index + offset]] = [next[index + offset], next[index]];
    onChange(next);
  };
  return (
    <Stack sx={{ gap: 1.5 }}>
      {value.map((pair, index) => (
        <Box key={index} sx={{ border: 1, borderColor: "divider", borderRadius: 2, p: 1.5 }}>
          <Stack direction="row" sx={{ justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", mb: 1 }}>
            <Typography variant="caption" color="text.secondary">Preparation {index + 1}</Typography>
            <Stack direction="row">
              <Button size="small" disabled={disabled || index === 0} onClick={() => reorder(index, -1)}>Move up</Button>
              <Button size="small" disabled={disabled || index === value.length - 1} onClick={() => reorder(index, 1)}>Move down</Button>
              <IconButton size="small" aria-label={`Remove preparation ${index + 1}`} disabled={disabled} onClick={() => onChange(value.filter((_, i) => i !== index))}>
                <Close fontSize="small" />
              </IconButton>
            </Stack>
          </Stack>
          <Stack sx={{ gap: 2 }}>
            {(["do", "undo"] as const).map((phase) => (
              <Box key={phase}>
                <Stack direction="row" sx={{ alignItems: "center", justifyContent: "space-between" }}>
                  <Typography variant="body2">{phase === "do" ? "Do" : "Undo"}</Typography>
                  <Button size="small" disabled={disabled || !(pair[phase]?.length)} onClick={() => set(index, phase, [])}>Clear</Button>
                </Stack>
                <CommandEditor value={pair[phase] ?? []} disabled={disabled} label={`Preparation ${index + 1}: ${phase}`} onChange={(command) => set(index, phase, command)} />
              </Box>
            ))}
          </Stack>
        </Box>
      ))}
      <Box>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => onChange([...value, { do: [], undo: [] }])}>Add Do / Undo pair</Button>
      </Box>
    </Stack>
  );
}

type NamedCommand = { name: string; command: string[] };

function NamedCommandListEditor({ value, onChange, disabled }: { value: NamedCommand[]; onChange: (value: NamedCommand[]) => void; disabled?: boolean }) {
  const set = (index: number, change: Partial<NamedCommand>) =>
    onChange(value.map((entry, i) => (i === index ? { ...entry, ...change } : entry)));
  return (
    <Stack sx={{ gap: 1.5 }}>
      {value.map((entry, index) => (
        <Box key={index} sx={{ border: 1, borderColor: "divider", borderRadius: 2, p: 1.5 }}>
          <Stack direction="row" sx={{ gap: 1, alignItems: "center", mb: 1.5 }}>
            <TextField
              label="Name"
              value={entry.name}
              disabled={disabled}
              placeholder="Lock the screen"
              onChange={(event) => set(index, { name: event.target.value.slice(0, 64) })}
            />
            <IconButton size="small" aria-label={`Remove command ${index + 1}`} disabled={disabled} onClick={() => onChange(value.filter((_, i) => i !== index))}>
              <Close fontSize="small" />
            </IconButton>
          </Stack>
          <CommandEditor value={entry.command} disabled={disabled} label={entry.name || `Command ${index + 1}`} onChange={(command) => set(index, { command })} />
        </Box>
      ))}
      <Box>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => onChange([...value, { name: "", command: [""] }])}>
          Add command
        </Button>
      </Box>
    </Stack>
  );
}

type SharedFolder = { name: string; path: string; write?: boolean; devices?: string[] };

/// Which devices see a folder: all that may take files, or the ones picked here.
function DevicePicker({ value, onChange, disabled }: { value: string[]; onChange: (value: string[]) => void; disabled?: boolean }) {
  const clients = useDaemon().clients?.clients ?? [];
  const known = clients.map((client) => ({ id: client.fingerprint, name: client.label ?? `Client ${fingerprint(client.fingerprint)}` }));
  const picked = value.map((id) => id.toLowerCase());
  // One that was revoked stays until it is taken off the list.
  const gone = picked.filter((id) => !known.some((client) => client.id === id)).map((id) => ({ id, name: `Unknown device ${fingerprint(id)}` }));
  const options = [...known, ...gone];
  return (
    <TextField
      select
      size="small"
      label="Shared with"
      value={picked}
      disabled={disabled}
      onChange={(event) => onChange(([] as string[]).concat(event.target.value as unknown as string[]))}
      slotProps={{
        inputLabel: { shrink: true },
        select: {
          multiple: true,
          displayEmpty: true,
          renderValue: (ids) =>
            (ids as string[]).length === 0
              ? "Every device that may take files"
              : (ids as string[]).map((id) => options.find((option) => option.id === id)?.name ?? id).join(", "),
        },
      }}
    >
      {options.length === 0 && <MenuItem disabled>No paired clients</MenuItem>}
      {options.map((option) => (
        <MenuItem key={option.id} value={option.id}>
          {option.name}
        </MenuItem>
      ))}
    </TextField>
  );
}

function SharedFolderListEditor({ value, onChange, disabled }: { value: SharedFolder[]; onChange: (value: SharedFolder[]) => void; disabled?: boolean }) {
  const set = (index: number, change: Partial<SharedFolder>) =>
    onChange(value.map((entry, i) => (i === index ? { ...entry, ...change } : entry)));
  return (
    <Stack sx={{ gap: 1.5 }}>
      {value.map((entry, index) => (
        <Stack key={index} sx={{ border: 1, borderColor: "divider", borderRadius: 2, p: 1.5, gap: 1.5 }}>
          <Stack direction="row" sx={{ gap: 1, alignItems: "center" }}>
            <TextField
              label="Name"
              value={entry.name}
              disabled={disabled}
              placeholder="Music"
              onChange={(event) => set(index, { name: event.target.value.slice(0, 64) })}
            />
            <IconButton size="small" aria-label={`Stop sharing folder ${index + 1}`} disabled={disabled} onClick={() => onChange(value.filter((_, i) => i !== index))}>
              <Close fontSize="small" />
            </IconButton>
          </Stack>
          <TextField
            label="Folder"
            value={entry.path}
            disabled={disabled}
            placeholder="~/Music"
            onChange={(event) => set(index, { path: event.target.value })}
            slotProps={{ htmlInput: { spellCheck: false } }}
          />
          <DevicePicker value={entry.devices ?? []} disabled={disabled} onChange={(devices) => set(index, { devices })} />
          <FormControlLabel
            control={<Switch checked={entry.write ?? false} disabled={disabled} onChange={(event) => set(index, { write: event.target.checked })} />}
            label={<Typography variant="body2">Devices that may send files can add some here</Typography>}
          />
        </Stack>
      ))}
      <Box>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => onChange([...value, { name: "", path: "", write: false }])}>
          Share a folder
        </Button>
      </Box>
    </Stack>
  );
}

function PathListEditor({
  value,
  onChange,
  disabled,
  placeholder = "$HOME/.local/share/applications",
  noun = "directory",
  icon = true,
}: {
  value: string[];
  onChange: (value: string[]) => void;
  disabled?: boolean;
  placeholder?: string;
  noun?: string;
  icon?: boolean;
}) {
  const paths = value.length === 0 ? [""] : value;
  const Noun = noun.charAt(0).toUpperCase() + noun.slice(1);
  return (
    <Stack sx={{ gap: 1 }}>
      {paths.map((path, index) => (
        <Stack key={index} direction="row" sx={{ gap: 1, alignItems: "center" }}>
          <TextField
            value={path}
            disabled={disabled}
            placeholder={placeholder}
            onChange={(event) => onChange(paths.map((p, i) => (i === index ? event.target.value : p)))}
            slotProps={{
              htmlInput: { "aria-label": `${Noun} ${index + 1}`, spellCheck: false },
              input: icon ? { startAdornment: <InputAdornment position="start"><FolderOutlined fontSize="small" /></InputAdornment> } : undefined,
            }}
          />
          <IconButton size="small" aria-label={`Remove ${noun}`} disabled={disabled || paths.length === 1} onClick={() => onChange(paths.filter((_, i) => i !== index))}>
            <Close fontSize="small" />
          </IconButton>
        </Stack>
      ))}
      <Box>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => onChange([...paths, ""])}>
          Add {noun}
        </Button>
      </Box>
    </Stack>
  );
}

/// Short strings (host names). Rows being typed, including a newly added
/// empty one, stay in the editor; the setting receives the non-empty ones.
function TextListEditor({
  value,
  onChange,
  disabled,
  placeholder,
}: {
  value: string[];
  onChange: (value: string[]) => void;
  disabled?: boolean;
  placeholder: string;
}) {
  const [rows, setRows] = useState<string[]>(value);
  const external = value.join("\n");
  useEffect(() => {
    setRows((current) => (current.map((row) => row.trim()).filter(Boolean).join("\n") === external ? current : external ? external.split("\n") : []));
  }, [external]);
  return (
    <PathListEditor
      value={rows}
      disabled={disabled}
      placeholder={placeholder}
      noun="entry"
      icon={false}
      onChange={(next) => {
        setRows(next);
        onChange(next.map((row) => row.trim()).filter(Boolean));
      }}
    />
  );
}

const VARIABLE_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;

/// Environment variables, one name and value per row. Rows being typed stay
/// in the editor; the setting receives the rows that have a name, and is unset
/// (`null`) when there are none.
function EnvironmentEditor({
  value,
  onChange,
  disabled,
}: {
  value: Record<string, string>;
  onChange: (value: Record<string, string> | null) => void;
  disabled?: boolean;
}) {
  const toRows = (env: Record<string, string>) => Object.entries(env).map(([name, text]) => [name, String(text)] as [string, string]);
  const external = JSON.stringify(value);
  const [rows, setRows] = useState<[string, string][]>(() => toRows(value));
  const toValue = (next: [string, string][]) => {
    const named = next.filter(([name]) => name.trim() !== "");
    return named.length === 0 ? null : Object.fromEntries(named.map(([name, text]) => [name.trim(), text]));
  };
  useEffect(() => {
    setRows((current) => (JSON.stringify(toValue(current) ?? {}) === external ? current : toRows(JSON.parse(external))));
  }, [external]);
  const update = (next: [string, string][]) => {
    setRows(next);
    onChange(toValue(next));
  };
  const shown = rows.length === 0 ? [["", ""] as [string, string]] : rows;
  return (
    <Stack sx={{ gap: 1 }}>
      {shown.map(([name, text], index) => {
        const invalid = name.trim() !== "" && !VARIABLE_NAME.test(name.trim());
        const duplicate = name.trim() !== "" && shown.findIndex(([other]) => other.trim() === name.trim()) !== index;
        return (
          <Stack key={index} direction="row" sx={{ gap: 1, alignItems: "flex-start" }}>
            <TextField
              value={name}
              disabled={disabled}
              placeholder="NAME"
              error={invalid || duplicate}
              helperText={invalid ? "Letters, digits and _" : duplicate ? "Already set above" : undefined}
              onChange={(event) => update(shown.map((row, i) => (i === index ? [event.target.value, row[1]] : row)))}
              slotProps={{ htmlInput: { "aria-label": `Variable ${index + 1} name`, spellCheck: false } }}
              sx={{ flex: 2, "& input": { fontFamily: "monospace", fontSize: 13 } }}
            />
            <TextField
              value={text}
              disabled={disabled}
              placeholder="value"
              onChange={(event) => update(shown.map((row, i) => (i === index ? [row[0], event.target.value] : row)))}
              slotProps={{ htmlInput: { "aria-label": `Variable ${index + 1} value`, spellCheck: false } }}
              sx={{ flex: 3, "& input": { fontFamily: "monospace", fontSize: 13 } }}
            />
            <IconButton
              size="small"
              aria-label="Remove variable"
              disabled={disabled || (rows.length <= 1 && name === "" && text === "")}
              onClick={() => update(shown.filter((_, i) => i !== index))}
              sx={{ mt: 1 }}
            >
              <Close fontSize="small" />
            </IconButton>
          </Stack>
        );
      })}
      <Box>
        <Button size="small" startIcon={<Add />} disabled={disabled} onClick={() => update([...shown, ["", ""]])}>
          Add variable
        </Button>
      </Box>
    </Stack>
  );
}

/// Control for a scalar or list field. Structured lists (applications,
/// scanners) have their own editors.
export function FieldControl(props: ControlProps) {
  const { spec, value, onChange, error, disabled } = props;
  const kind = spec.kind;
  switch (kind.type) {
    case "bool":
      return (
        <Switch
          checked={Boolean(value)}
          disabled={disabled}
          onChange={(event) => onChange(event.target.checked)}
          slotProps={{ input: { "aria-label": spec.label } }}
        />
      );
    case "choice":
    case "integer_choice": {
      const options = kind.options.map((option) => ({
        ...option,
        value: String(option.value),
        legacy: "legacy" in option && option.legacy,
      })).filter((option) => !option.legacy || option.value === String(value));
      const current = options.find((option) => option.value === String(value));
      return (
        <TextField
          select
          value={value == null ? "" : String(value)}
          disabled={disabled}
          error={Boolean(error)}
          helperText={error ?? current?.description ?? " "}
          onChange={(event) =>
            onChange(event.target.value === "" ? null : kind.type === "integer_choice" ? Number(event.target.value) : event.target.value)
          }
          slotProps={{
            htmlInput: { "aria-label": spec.label },
            select: {
              displayEmpty: true,
              renderValue: (selected) =>
                selected === "" ? kind.unset_label ?? "" : current?.label ?? String(selected),
            },
          }}
        >
          {kind.unset_label && <MenuItem value="">{kind.unset_label}</MenuItem>}
          {options.map((option) => (
            <MenuItem key={option.value} value={option.value} disabled={option.legacy}>
              <Stack>
                <span>{option.label}</span>
                <Typography variant="caption" color="text.secondary" sx={{ whiteSpace: "normal" }}>
                  {option.description}
                </Typography>
              </Stack>
            </MenuItem>
          ))}
        </TextField>
      );
    }
    case "integer":
    case "number":
    case "port":
      return <NumberControl {...props} />;
    case "text": {
      const set = (text: string) => onChange(kind.optional && text === "" ? null : text);
      const text = value == null ? "" : String(value);
      if (kind.suggestions.length > 0) {
        return (
          <Autocomplete
            freeSolo
            options={kind.suggestions}
            value={text}
            disabled={disabled}
            onInputChange={(_, input) => set(input)}
            renderInput={(params) => (
              <TextField
                {...params}
                placeholder={kind.placeholder ?? undefined}
                error={Boolean(error)}
                helperText={error ?? (kind.optional ? "Leave empty to unset" : " ")}
                slotProps={{ ...params.slotProps, htmlInput: { ...params.slotProps.htmlInput, "aria-label": spec.label, spellCheck: false } }}
              />
            )}
          />
        );
      }
      return (
        <TextField
          value={text}
          disabled={disabled}
          placeholder={kind.placeholder ?? undefined}
          error={Boolean(error)}
          helperText={error ?? (kind.optional ? "Leave empty to unset" : " ")}
          onChange={(event) => set(event.target.value)}
          slotProps={{ htmlInput: { "aria-label": spec.label, spellCheck: false } }}
        />
      );
    }
    case "path":
      return (
        <TextField
          value={value == null ? "" : String(value)}
          disabled={disabled}
          error={Boolean(error)}
          helperText={error ?? (kind.expands ? "~ and $VARIABLES are expanded" : kind.optional ? "Leave empty to unset" : " ")}
          onChange={(event) => onChange(kind.optional && event.target.value === "" ? null : event.target.value)}
          slotProps={{
            htmlInput: { "aria-label": spec.label, spellCheck: false },
            input: { startAdornment: <InputAdornment position="start"><FolderOutlined fontSize="small" /></InputAdornment> },
          }}
        />
      );
    case "command":
      return (
        <>
          <CommandEditor value={(value as string[]) ?? []} disabled={disabled} placeholders={kind.placeholders} label={spec.label} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    case "command_list":
      return <CommandListEditor value={(value as string[][]) ?? []} disabled={disabled} onChange={onChange} />;
    case "prep_command_list":
      return (
        <>
          <PrepCommandListEditor value={(value as PrepCommand[]) ?? []} disabled={disabled} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    case "named_command_list":
      return (
        <>
          <NamedCommandListEditor value={(value as NamedCommand[]) ?? []} disabled={disabled} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    case "shared_folder_list":
      return (
        <>
          <SharedFolderListEditor value={(value as SharedFolder[]) ?? []} disabled={disabled} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    case "path_list":
      return (
        <>
          <PathListEditor value={(value as string[]) ?? []} disabled={disabled} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    case "text_list":
      return (
        <>
          <TextListEditor value={(value as string[]) ?? []} disabled={disabled} placeholder={kind.placeholder ?? ""} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    case "environment":
      return (
        <>
          <EnvironmentEditor value={(value as Record<string, string> | null) ?? {}} disabled={disabled} onChange={onChange} />
          {error && <FormHelperText error>{error}</FormHelperText>}
        </>
      );
    default:
      return null;
  }
}

/// Label, help and markers for one field, with its control. `reset` marks a
/// value that is not the default and offers to go back to it.
export function FieldRow({
  spec,
  changed,
  note,
  reset,
  children,
}: {
  spec: FieldSpec;
  changed?: boolean;
  note?: string | null;
  reset?: { defaultText: string | null; onReset: () => void; disabled?: boolean };
  children: ReactNode;
}) {
  const inline = spec.kind.type === "bool";
  const wide = ["command", "command_list", "prep_command_list", "named_command_list", "shared_folder_list", "path_list", "text_list", "environment"].includes(spec.kind.type);
  return (
    // Stacks by the width the row gets, not the window's: menus and dialogs take part of it.
    <Box sx={{ containerType: "inline-size" }}>
      <Stack
        sx={{
          flexDirection: inline ? "row" : "column",
          alignItems: inline ? "center" : "stretch",
          gap: inline ? 2 : wide ? 1.5 : 1,
          py: 2,
          ...(!inline && !wide && { "@container (min-width: 560px)": { flexDirection: "row", alignItems: "flex-start", gap: 3 } }),
        }}
      >
        <Box sx={{ flex: 1, minWidth: 0 }}>
          <Stack direction="row" sx={{ alignItems: "center", gap: 1, flexWrap: "wrap" }}>
            <Typography variant="subtitle2">{spec.label}</Typography>
            {spec.advanced && <Chip label="Advanced" size="small" variant="outlined" sx={{ height: 20, fontSize: 11 }} />}
            {changed && <Chip label="Changed" size="small" color="primary" sx={{ height: 20, fontSize: 11 }} />}
          </Stack>
          <Typography variant="body2" color="text.secondary" sx={{ mt: 0.25 }}>
            {spec.help}
          </Typography>
          {spec.caution && (
            <Stack direction="row" sx={{ gap: 0.5, mt: 0.5, alignItems: "center", color: "warning.main" }}>
              <WarningAmber sx={{ fontSize: 16 }} />
              <Typography variant="caption">{spec.caution}</Typography>
            </Stack>
          )}
          {note && (
            <Typography variant="body2" color="info.main" sx={{ mt: 0.5 }}>
              {note}
            </Typography>
          )}
          <Typography variant="caption" color="text.disabled" component="div" sx={{ fontFamily: "monospace", overflowWrap: "anywhere" }}>
            {spec.path}
          </Typography>
          {reset && (
            <Stack direction="row" sx={{ alignItems: "center", gap: 0.5, flexWrap: "wrap" }}>
              <Typography variant="caption" color="text.secondary" sx={{ overflowWrap: "anywhere" }}>
                {reset.defaultText === null ? "Not the default" : `Default: ${reset.defaultText}`}
              </Typography>
              <Button size="small" onClick={reset.onReset} disabled={reset.disabled} aria-label={`Reset ${spec.label} to its default`} sx={{ py: 0, minWidth: 0 }}>
                Reset
              </Button>
            </Stack>
          )}
        </Box>
        <Box
          sx={{
            width: inline ? "auto" : "100%",
            flexShrink: 0,
            ...(!inline && !wide && { "@container (min-width: 560px)": { width: "clamp(240px, 45%, 380px)" } }),
          }}
        >
          {children}
        </Box>
      </Stack>
    </Box>
  );
}
