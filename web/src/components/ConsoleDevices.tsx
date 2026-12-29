// Which devices have a console: the dialog behind "Choose devices" on each card of the Consoles page.

import { useState, type ReactNode } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Checkbox from "@mui/material/Checkbox";
import Dialog from "@mui/material/Dialog";
import DialogActions from "@mui/material/DialogActions";
import DialogContent from "@mui/material/DialogContent";
import DialogTitle from "@mui/material/DialogTitle";
import FormControlLabel from "@mui/material/FormControlLabel";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import { ConsoleBadge } from "./ConsoleParts";
import { api, errorMessage } from "../api/client";
import { HOST_CONSOLE, type Console, type PairedClient } from "../api/types";
import { assignments, comesWithMain, consolesOf, deviceName, faceOf, hasNothing, isAssigned, labelOf, list, MAIN_CONSOLE, mainChange, needsMain } from "../state/consoles";
import { useDaemon } from "../state/daemon";

/// What the operator changed and did not save yet, by the devices' fingerprints.
export interface DeviceDraft {
  wanted: ReadonlyMap<string, boolean>;
  /** Devices that keep the Main console beside their first console. */
  keepMain: ReadonlySet<string>;
}

/// What a device has now.
function nowText(client: PairedClient, consoles: Console[]): string {
  if (hasNothing(client)) return "Now: no console, so it is offered nothing";
  const names = list(consolesOf(client, consoles));
  return `Now: ${names}${client.settings.console_choices.length === 0 ? ", by default" : ""}`;
}

function DeviceRow({
  id,
  client,
  clients,
  consoles,
  draft,
  onChange,
  busy,
}: {
  id: string;
  client: PairedClient;
  clients: PairedClient[];
  consoles: Console[];
  draft: DeviceDraft;
  onChange: (draft: DeviceDraft) => void;
  busy: boolean;
}) {
  const { fingerprint } = client;
  const name = deviceName(client, clients);
  const label = labelOf(id, consoles);
  const locked = id === HOST_CONSOLE && needsMain(client);
  const checked = locked || (draft.wanted.get(fingerprint) ?? isAssigned(client, id));
  const keeps = draft.keepMain.has(fingerprint);
  const change = locked ? null : mainChange(client, id, checked, keeps);
  const parts = comesWithMain([client]);
  const others = list(consolesOf(client, consoles).filter((other) => other !== label));
  const texts: Record<NonNullable<typeof change>, ReactNode> = {
    replaced: (
      <>
        {label} takes the place of the Main console. <b>{name}</b> loses {parts}.
      </>
    ),
    kept: (
      <>
        <b>{name}</b> keeps the Main console, too, with {parts}.
      </>
    ),
    returned: (
      <>
        <b>{name}</b> has no other console, so it gets the Main console, with {parts}. If it should not have that, first give it another console.
      </>
    ),
    given: (
      <>
        <b>{name}</b> gets {parts}.
      </>
    ),
    taken: (
      <>
        <b>{name}</b> loses {parts}. It keeps {others}.
      </>
    ),
  };

  const want = (wanted: boolean) => onChange({ ...draft, wanted: new Map(draft.wanted).set(fingerprint, wanted) });
  const keep = (kept: boolean) => {
    const keepMain = new Set(draft.keepMain);
    if (kept) keepMain.add(fingerprint);
    else keepMain.delete(fingerprint);
    onChange({ ...draft, keepMain });
  };
  return (
    <Box component="li">
      <FormControlLabel
        sx={{ alignItems: "flex-start", mr: 0 }}
        control={<Checkbox checked={checked} disabled={busy || locked} onChange={(event) => want(event.target.checked)} />}
        label={
          <Box sx={{ pt: 1, overflowWrap: "anywhere" }}>
            <Typography>{name}</Typography>
            <Typography variant="body2" color="text.secondary">
              {locked ? "Has no other console. To take the Main console away, give it another one." : nowText(client, consoles)}
            </Typography>
          </Box>
        }
      />
      {change && (
        <Alert severity={change === "kept" ? "info" : "warning"} sx={{ mt: 0.5, mb: 1, overflowWrap: "anywhere" }}>
          {texts[change]}
          {client.settings.console_choices.length === 0 && (
            <FormControlLabel
              sx={{ display: "flex", mt: 0.5 }}
              control={<Checkbox size="small" color="default" checked={keeps} disabled={busy} onChange={(event) => keep(event.target.checked)} />}
              label="Keep the Main console, too"
            />
          )}
        </Alert>
      )}
    </Box>
  );
}

/// Every paired device with a tick, and below a changed one what that means for it.
export function DeviceChoices({
  id,
  clients,
  consoles,
  draft,
  onChange,
  busy = false,
}: {
  /// A console, or `HOST_CONSOLE`.
  id: string;
  clients: PairedClient[];
  consoles: Console[];
  draft: DeviceDraft;
  onChange: (draft: DeviceDraft) => void;
  busy?: boolean;
}) {
  if (clients.length === 0) return <Typography>No device is paired yet. Pair one under Clients.</Typography>;
  return (
    <>
      <Typography variant="body2" color="text.secondary" sx={{ mb: 1 }}>
        A device can have several consoles. If more than one of them has the game that it starts, it asks which one to use.
      </Typography>
      <Stack component="ul" role="list" sx={{ m: 0, p: 0, listStyle: "none", gap: 0.5 }}>
        {clients.map((client) => (
          <DeviceRow key={client.fingerprint} id={id} client={client} clients={clients} consoles={consoles} draft={draft} onChange={onChange} busy={busy} />
        ))}
      </Stack>
    </>
  );
}

export function DevicesDialog({ id, clients, consoles, onClose }: { id: string; clients: PairedClient[]; consoles: Console[]; onClose: () => void }) {
  const daemon = useDaemon();
  const [draft, setDraft] = useState<DeviceDraft>({ wanted: new Map(), keepMain: new Set() });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const label = id === HOST_CONSOLE ? `the ${MAIN_CONSOLE}` : labelOf(id, consoles);
  const requests = assignments(id, clients, draft.wanted, draft.keepMain);
  const has = clients.filter((client) => isAssigned(client, id)).map((client) => client.fingerprint);
  const changed = requests.length > 1 || requests[0].clients.join() !== has.join();

  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      for (const request of requests) await api.setConsoleClients(request.id, request.clients);
      daemon.notify("success", `The devices of ${label} were changed.`);
      onClose();
    } catch (e) {
      setError(errorMessage(e));
      setBusy(false);
    }
  };
  return (
    <Dialog open onClose={busy ? undefined : onClose} maxWidth="sm" fullWidth>
      <DialogTitle sx={{ display: "flex", alignItems: "center", gap: 1.5 }}>
        <ConsoleBadge console={faceOf(id, daemon.consoles)} size={32} />
        <Box component="span" sx={{ minWidth: 0, overflowWrap: "anywhere" }}>
          Devices of {label}
        </Box>
      </DialogTitle>
      <DialogContent dividers>
        <DeviceChoices id={id} clients={clients} consoles={consoles} draft={draft} onChange={setDraft} busy={busy} />
      </DialogContent>
      {error && (
        <Alert severity="error" sx={{ mx: 3, mt: 2, overflowWrap: "anywhere" }}>
          {error}
        </Alert>
      )}
      <DialogActions sx={{ px: 3, py: 2 }}>
        <Button onClick={onClose} disabled={busy}>
          Cancel
        </Button>
        <Button variant="contained" disabled={busy || !changed} onClick={() => void save()}>
          Save
        </Button>
      </DialogActions>
    </Dialog>
  );
}
