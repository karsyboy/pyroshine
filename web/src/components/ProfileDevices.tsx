// Which devices have a profile: the dialog behind "Choose devices" on each card of the Profiles page.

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
import { ProfileBadge } from "./ProfileParts";
import { api, errorMessage } from "../api/client";
import { HOST_PROFILE, type Profile, type PairedClient } from "../api/types";
import { assignments, comesWithMain, profilesOf, deviceName, faceOf, hasNothing, isAssigned, labelOf, list, MAIN_PROFILE, mainChange, needsMain } from "../state/profiles";
import { useDaemon } from "../state/daemon";

/// What the operator changed and did not save yet, by the devices' fingerprints.
export interface DeviceDraft {
  wanted: ReadonlyMap<string, boolean>;
  /** Devices that keep the Main profile beside their first profile. */
  keepMain: ReadonlySet<string>;
}

/// What a device has now.
function nowText(client: PairedClient, profiles: Profile[]): string {
  if (hasNothing(client)) return "Now: no profile, so it is offered nothing";
  const names = list(profilesOf(client, profiles));
  return `Now: ${names}${client.settings.profile_choices.length === 0 ? ", by default" : ""}`;
}

function DeviceRow({
  id,
  client,
  clients,
  profiles,
  draft,
  onChange,
  busy,
}: {
  id: string;
  client: PairedClient;
  clients: PairedClient[];
  profiles: Profile[];
  draft: DeviceDraft;
  onChange: (draft: DeviceDraft) => void;
  busy: boolean;
}) {
  const { fingerprint } = client;
  const name = deviceName(client, clients);
  const label = labelOf(id, profiles);
  const locked = id === HOST_PROFILE && needsMain(client);
  const checked = locked || (draft.wanted.get(fingerprint) ?? isAssigned(client, id));
  const keeps = draft.keepMain.has(fingerprint);
  const change = locked ? null : mainChange(client, id, checked, keeps);
  const parts = comesWithMain([client]);
  const others = list(profilesOf(client, profiles).filter((other) => other !== label));
  const texts: Record<NonNullable<typeof change>, ReactNode> = {
    replaced: (
      <>
        {label} takes the place of the Main profile. <b>{name}</b> loses {parts}.
      </>
    ),
    kept: (
      <>
        <b>{name}</b> keeps the Main profile, too, with {parts}.
      </>
    ),
    returned: (
      <>
        <b>{name}</b> has no other profile, so it gets the Main profile, with {parts}. If it should not have that, first give it another profile.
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
              {locked ? "Has no other profile. To take the Main profile away, give it another one." : nowText(client, profiles)}
            </Typography>
          </Box>
        }
      />
      {change && (
        <Alert severity={change === "kept" ? "info" : "warning"} sx={{ mt: 0.5, mb: 1, overflowWrap: "anywhere" }}>
          {texts[change]}
          {client.settings.profile_choices.length === 0 && (
            <FormControlLabel
              sx={{ display: "flex", mt: 0.5 }}
              control={<Checkbox size="small" color="default" checked={keeps} disabled={busy} onChange={(event) => keep(event.target.checked)} />}
              label="Keep the Main profile, too"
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
  profiles,
  draft,
  onChange,
  busy = false,
}: {
  /// A profile, or `HOST_PROFILE`.
  id: string;
  clients: PairedClient[];
  profiles: Profile[];
  draft: DeviceDraft;
  onChange: (draft: DeviceDraft) => void;
  busy?: boolean;
}) {
  if (clients.length === 0) return <Typography>No device is paired yet. Pair one under Clients.</Typography>;
  return (
    <>
      <Typography variant="body2" color="text.secondary" sx={{ mb: 1 }}>
        A device can have several profiles. If more than one of them has the game that it starts, it asks which one to use.
      </Typography>
      <Stack component="ul" role="list" sx={{ m: 0, p: 0, listStyle: "none", gap: 0.5 }}>
        {clients.map((client) => (
          <DeviceRow key={client.fingerprint} id={id} client={client} clients={clients} profiles={profiles} draft={draft} onChange={onChange} busy={busy} />
        ))}
      </Stack>
    </>
  );
}

export function DevicesDialog({ id, clients, profiles, onClose }: { id: string; clients: PairedClient[]; profiles: Profile[]; onClose: () => void }) {
  const daemon = useDaemon();
  const [draft, setDraft] = useState<DeviceDraft>({ wanted: new Map(), keepMain: new Set() });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const label = id === HOST_PROFILE ? `the ${MAIN_PROFILE}` : labelOf(id, profiles);
  const requests = assignments(id, clients, draft.wanted, draft.keepMain);
  const has = clients.filter((client) => isAssigned(client, id)).map((client) => client.fingerprint);
  const changed = requests.length > 1 || requests[0].clients.join() !== has.join();

  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      for (const request of requests) await api.setProfileClients(request.id, request.clients);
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
        <ProfileBadge profile={faceOf(id, daemon.profiles)} size={32} />
        <Box component="span" sx={{ minWidth: 0, overflowWrap: "anywhere" }}>
          Devices of {label}
        </Box>
      </DialogTitle>
      <DialogContent dividers>
        <DeviceChoices id={id} clients={clients} profiles={profiles} draft={draft} onChange={setDraft} busy={busy} />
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
