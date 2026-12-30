// Which devices are offered Desktop Mode: on the Consoles page, and in Settings, also without consoles.

import Box from "@mui/material/Box";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import FormControlLabel from "@mui/material/FormControlLabel";
import Switch from "@mui/material/Switch";
import Typography from "@mui/material/Typography";
import { api, errorMessage } from "../api/client";
import type { PairedClient } from "../api/types";
import { deviceName, hasMainConsole, list } from "../state/consoles";
import { useDaemon } from "../state/daemon";

export function DesktopDevices({ clients, onChange }: { clients: PairedClient[]; onChange: (client: PairedClient, allowed: boolean) => void }) {
  const offered = clients.filter(hasMainConsole);
  const others = clients.filter((client) => !hasMainConsole(client)).map((client) => deviceName(client, clients));
  if (clients.length === 0) return <Typography variant="body2">No device is paired yet.</Typography>;
  return (
    <>
      <Box sx={{ display: "grid", gridTemplateColumns: "repeat(auto-fill, minmax(min(100%, 240px), 1fr))", columnGap: 3 }}>
        {offered.map((client) => (
          <FormControlLabel
            key={client.fingerprint}
            sx={{ mr: 0, overflowWrap: "anywhere" }}
            control={<Switch checked={client.settings.desktop_mode} onChange={(event) => onChange(client, event.target.checked)} />}
            label={deviceName(client, clients)}
          />
        ))}
      </Box>
      {others.length > 0 && (
        <Typography variant="body2" color="text.secondary" sx={{ mt: offered.length > 0 ? 1.5 : 0, overflowWrap: "anywhere" }}>
          Never for {list(others)}: {others.length === 1 ? "it does" : "they do"} not have the Main console.
        </Typography>
      )}
    </>
  );
}

/// `off`: Desktop Mode is turned off on this PC.
export function DesktopDevicesCard({ off = false }: { off?: boolean }) {
  const daemon = useDaemon();
  const clients = daemon.clients?.clients ?? [];
  const consoles = daemon.consoles?.consoles ?? [];
  const change = async (client: PairedClient, allowed: boolean) => {
    try {
      await api.allowDesktopMode(client.fingerprint, allowed);
    } catch (e) {
      daemon.notify("error", errorMessage(e));
    }
  };
  return (
    <Card component="section" aria-label="Devices that see Desktop Mode">
      <CardContent>
        <Typography variant="h6" component="h2">
          Devices that see Desktop Mode
        </Typography>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 1.5, maxWidth: "75ch" }}>
          Desktop Mode shows this PC's own desktop. {consoles.length > 0 ? "Only a device with the Main console can have it." : "Every paired device has it unless you turn it off here."} A change is saved at
          once, and a stream that is running goes on.
          {off && " Desktop Mode is off on this PC now, so no device sees it. Turn it on in Settings, Desktop Mode."}
        </Typography>
        <DesktopDevices clients={clients} onChange={(client, allowed) => void change(client, allowed)} />
      </CardContent>
    </Card>
  );
}
