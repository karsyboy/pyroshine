// Which console a paired client uses, in its stream settings.

import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Checkbox from "@mui/material/Checkbox";
import FormControlLabel from "@mui/material/FormControlLabel";
import FormGroup from "@mui/material/FormGroup";
import Link from "@mui/material/Link";
import MenuItem from "@mui/material/MenuItem";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import { HOST_CONSOLE, type ClientSettings, type Console } from "../api/types";
import { labelOf, withChoice } from "../state/consoles";

const OWN_STEAM = "This PC's own Steam";

/// What the device plays with, for the field's help.
export function consoleHelp(console: string | null, consoles: Console[]): string {
  if (console === null) return "Steam and its games use this PC's own sign-in and saves.";
  return `Steam and its games use the sign-in and saves of ${labelOf(console, consoles)}. Applies to the next game this device starts.`;
}

export function ClientConsole({
  settings,
  consoles,
  busy,
  onChange,
}: {
  settings: ClientSettings;
  consoles: Console[];
  busy: boolean;
  onChange: (changes: Partial<ClientSettings>) => void;
}) {
  const { console, console_choices: choices, console_only: only } = settings;
  const ids = consoles.map((candidate) => candidate.id);
  // What the settings name but this PC does not have can still be taken out.
  const listed = [HOST_CONSOLE, ...ids, ...choices.filter((id) => id !== HOST_CONSOLE && !ids.includes(id))];
  const offered = console !== null || choices.length > 0;

  const select = (
    <TextField
      select
      label="Console"
      disabled={busy}
      value={console ?? ""}
      helperText={
        consoles.length > 0 ? (
          consoleHelp(console, consoles)
        ) : (
          <>
            To give this device a Steam of its own, first <Link href="#/consoles">make a console</Link>.
          </>
        )
      }
      onChange={(event) => onChange({ console: event.target.value || null })}
      slotProps={{ select: { displayEmpty: true }, inputLabel: { shrink: true } }}
    >
      <MenuItem value="">{OWN_STEAM}</MenuItem>
      {[...ids, ...(console !== null && !ids.includes(console) ? [console] : [])].map((id) => (
        <MenuItem key={id} value={id}>
          {labelOf(id, consoles)}
        </MenuItem>
      ))}
    </TextField>
  );
  // Without consoles there is nothing to switch between or to be limited to.
  if (consoles.length === 0 && !offered && !only) return select;

  return (
    <Stack component="section" aria-label="Console" sx={{ gridColumn: "1 / -1", gap: 2, borderTop: 1, borderColor: "divider", pt: 2.5 }}>
      <Box sx={{ maxWidth: { md: "calc(50% - 12px)" } }}>{select}</Box>
      <Box>
        <Typography variant="body2">May switch between</Typography>
        <Typography variant="caption" color="text.secondary" component="p">
          Each one is an entry at the top of the device's list of games. Starting it there changes this device's console. Choose none to leave the
          list as it is.
        </Typography>
        <FormGroup row sx={{ columnGap: 1 }}>
          {listed.map((id) => (
            <FormControlLabel
              key={id}
              control={
                <Checkbox
                  checked={choices.includes(id)}
                  disabled={busy}
                  onChange={(event) => onChange({ console_choices: withChoice(choices, id, event.target.checked, [HOST_CONSOLE, ...ids]) })}
                />
              }
              label={<Typography variant="body2">{labelOf(id, consoles)}</Typography>}
            />
          ))}
        </FormGroup>
        {choices.length > 0 && !choices.includes(console ?? HOST_CONSOLE) && (
          <Typography variant="caption" color="text.secondary" component="p">
            {labelOf(console ?? HOST_CONSOLE, consoles)} is not chosen here, so the device cannot switch back to it.
          </Typography>
        )}
      </Box>
      <FormControlLabel
        sx={{ alignItems: "flex-start", mr: 0 }}
        control={<Switch checked={only} disabled={busy || (!only && !offered)} onChange={(event) => onChange({ console_only: event.target.checked })} />}
        label={
          <Box sx={{ pt: 0.75 }}>
            <Typography variant="body2">Only this console</Typography>
            <Typography variant="caption" color="text.secondary" component="p">
              {offered || only
                ? `The device is offered only what runs in its console${choices.length > 0 ? ", and what it may switch to" : ""}: no other applications of this PC and no Desktop Mode.`
                : "Choose a console first."}
            </Typography>
          </Box>
        }
      />
      {only && !offered && (
        <Alert severity="warning">This device is offered nothing now. Choose a console for it, or turn off “Only this console”.</Alert>
      )}
    </Stack>
  );
}
