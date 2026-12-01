import { useEffect, useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import { api, errorMessage } from "../api/client";
import type { DesktopStatus } from "../api/types";
import { useDaemon, useNow } from "../state/daemon";

/// Phases in which the host's displays or audio are changed and may need restoring.
const ACTIVE = ["active", "grace", "preparing", "restoring", "recovery_required"];

/** The host's Desktop Mode state, polled while the server is connected. */
export function useDesktopStatus(): [DesktopStatus | null, (status: DesktopStatus) => void] {
  const daemon = useDaemon();
  const [status, setStatus] = useState<DesktopStatus | null>(null);
  useEffect(() => {
    if (!daemon.connected) return;
    let active = true;
    const poll = () => {
      void api
        .desktopStatus()
        .then((next) => {
          if (active) setStatus(next);
        })
        .catch(() => {});
    };
    poll();
    const timer = setInterval(poll, 2000);
    return () => {
      active = false;
      clearInterval(timer);
    };
  }, [daemon.connected]);
  return [status, setStatus];
}

export function DesktopPanel({ status, busy, onAuthorize, onRestore }: { status: DesktopStatus; busy: boolean; onAuthorize: () => void; onRestore: () => void }) {
  const now = useNow();
  const active = ACTIVE.includes(status.phase);
  const remaining = status.grace_deadline_ms == null ? null : Math.max(0, Math.ceil((status.grace_deadline_ms - now) / 1000));
  return (
    <Card sx={{ mb: 3 }}>
      <CardContent>
        <Typography variant="subtitle1" sx={{ fontWeight: 600 }}>
          Desktop Mode controls
        </Typography>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 1 }}>
          <b>Authorize remote input</b> opens your desktop's permission prompt so clients can use the keyboard and
          mouse; accept it on the host. <b>Restore desktop</b> ends Desktop Mode and brings your monitors and audio
          back.
        </Typography>
        {status.phase === "disabled" && (
          <Typography variant="body2" color="text.secondary">
            Turn on Desktop Mode above, save, and restart Pyroshine to use this.
          </Typography>
        )}
        {status.reason && (
          <Alert severity={status.phase === "recovery_required" ? "error" : "info"} sx={{ my: 1 }}>
            {status.reason}
          </Alert>
        )}
        {status.mode && active && (
          <Typography>
            {status.mode.width} × {status.mode.height} @ {status.mode.refresh_millihertz / 1000} Hz · SDR virtual display
          </Typography>
        )}
        {remaining != null && <Typography>Your monitors come back in {remaining} seconds if the client doesn't reconnect.</Typography>}
        {status.audio_remote_only && (
          <Typography color="text.secondary">Desktop sound is going to the client. It switches back when Desktop Mode ends.</Typography>
        )}
        {status.phase !== "disabled" && !status.supported && !active && (
          <Typography variant="body2" color="text.secondary">
            Desktop Mode isn't available on this desktop.
          </Typography>
        )}
        {status.phase !== "disabled" && (status.supported || active) && (
          <Stack direction="row" sx={{ gap: 1, mt: 2, flexWrap: "wrap" }}>
            <Button disabled={busy || active || !status.supported} onClick={onAuthorize}>
              Authorize remote input
            </Button>
            <Button disabled={busy || !active} onClick={onRestore} variant="outlined">
              Restore desktop
            </Button>
          </Stack>
        )}
      </CardContent>
    </Card>
  );
}

/// Shown in Settings → Desktop Mode: authorize remote input ahead of a stream, and put the
/// host's displays and audio back if a stream left them changed.
export function DesktopModeControls() {
  const daemon = useDaemon();
  const [status, setStatus] = useDesktopStatus();
  const [busy, setBusy] = useState(false);
  if (!status) return null;
  const act = async (restore: boolean) => {
    setBusy(true);
    try {
      if (restore) {
        setStatus(await api.restoreDesktop());
        daemon.notify("success", "Desktop restored.");
      } else {
        await api.authorizeDesktop();
        daemon.notify("success", "Remote input authorized.");
      }
    } catch (error) {
      daemon.notify("error", errorMessage(error));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Box sx={{ mb: 3 }}>
      <DesktopPanel status={status} busy={busy} onAuthorize={() => void act(false)} onRestore={() => void act(true)} />
    </Box>
  );
}

/// On Home, only when a Desktop Mode stream left the host's displays or audio changed.
export function DesktopRecoveryNotice({ navigate }: { navigate: (to: string) => void }) {
  const [status] = useDesktopStatus();
  if (!status || (status.phase !== "recovery_required" && status.phase !== "grace")) return null;
  return (
    <Alert
      severity={status.phase === "recovery_required" ? "error" : "info"}
      sx={{ mb: 3 }}
      action={
        <Button color="inherit" size="small" onClick={() => navigate("settings?section=desktop")}>
          Open
        </Button>
      }
    >
      {status.phase === "recovery_required"
        ? `Desktop Mode couldn't put your displays back${status.reason ? `: ${status.reason}` : "."}`
        : "Desktop Mode is waiting for the client to reconnect."}
    </Alert>
  );
}
