import { useCallback, useEffect, useRef, useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Chip from "@mui/material/Chip";
import Divider from "@mui/material/Divider";
import Stack from "@mui/material/Stack";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import Logout from "@mui/icons-material/Logout";
import { api, download, errorMessage } from "../api/client";
import type { RestorePlan, WebSession } from "../api/types";
import { ConfirmDialog, CopyableCommand, Facts, PageHeader } from "../components/common";
import { RestartButton } from "../components/Restart";
import { useAuth } from "../state/auth";
import { useDaemon } from "../state/daemon";
import { relative } from "../util/format";

function PasswordCard() {
  const auth = useAuth();
  const { notify } = useDaemon();
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const [confirm, setConfirm] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const min = auth.state?.min_password_length ?? 8;
  const valid = current.length > 0 && next.length >= min && next === confirm;

  const submit = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.changePassword(current, next);
      setCurrent("");
      setNext("");
      setConfirm("");
      notify("success", "Password changed. Other browsers have been signed out.");
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card>
      <CardContent sx={{ p: { xs: 2, sm: 3 } }}>
        <Typography variant="h6" sx={{ mb: 0.5 }}>
          Administrator password
        </Typography>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
          Changing it signs out every other browser. Forgot it? Run <code>pyroshine web setup --reset</code> on the host.
        </Typography>
        <Box
          component="form"
          onSubmit={(event) => {
            event.preventDefault();
            if (valid && !busy) void submit();
          }}
        >
          <Stack sx={{ gap: 2, maxWidth: 420 }}>
            <TextField label="Current password" type="password" autoComplete="current-password" value={current} onChange={(e) => setCurrent(e.target.value)} />
            <TextField
              label="New password"
              type="password"
              autoComplete="new-password"
              value={next}
              helperText={`At least ${min} characters.`}
              onChange={(e) => setNext(e.target.value)}
            />
            <TextField
              label="Repeat the new password"
              type="password"
              autoComplete="new-password"
              value={confirm}
              error={confirm.length > 0 && confirm !== next}
              onChange={(e) => setConfirm(e.target.value)}
            />
            {error && <Alert severity="error">{error}</Alert>}
            <Box>
              <Button type="submit" variant="contained" disabled={!valid || busy}>
                Change password
              </Button>
            </Box>
          </Stack>
        </Box>
      </CardContent>
    </Card>
  );
}

function SessionsCard() {
  const auth = useAuth();
  const { notify } = useDaemon();
  const [sessions, setSessions] = useState<WebSession[] | null>(null);

  const load = useCallback(() => {
    api.webSessions().then(setSessions, (e) => notify("error", errorMessage(e)));
  }, [notify]);
  useEffect(load, [load]);

  const revoke = async (id: string) => {
    try {
      await api.revokeWebSession(id);
      load();
    } catch (e) {
      notify("error", errorMessage(e));
    }
  };

  return (
    <Card>
      <CardContent sx={{ p: { xs: 2, sm: 3 } }}>
        <Stack direction="row" sx={{ justifyContent: "space-between", alignItems: "flex-start", gap: 2, flexWrap: "wrap", mb: 1 }}>
          <Box>
            <Typography variant="h6">Signed-in browsers</Typography>
            <Typography variant="body2" color="text.secondary">
              Browsers stay signed in for 30 days, or 7 days if unused.
            </Typography>
          </Box>
          <Button variant="outlined" startIcon={<Logout />} onClick={() => void auth.logout()}>
            Sign out
          </Button>
        </Stack>
        {sessions === null ? null : (
          <Stack divider={<Divider flexItem />} sx={{ mt: 1 }}>
            {sessions.map((session) => (
              <Stack key={session.id} direction={{ xs: "column", sm: "row" }} sx={{ py: 1.5, gap: 1, alignItems: { sm: "center" } }}>
                <Box sx={{ flex: 1, minWidth: 0 }}>
                  <Typography variant="body2" noWrap title={session.agent}>
                    {session.agent || "Unknown browser"}
                  </Typography>
                  <Typography variant="body2" color="text.secondary">
                    From {session.address} · signed in {relative(session.created_at_ms)} · last used {relative(session.last_used_at_ms)}
                  </Typography>
                </Box>
                {session.current ? (
                  <Chip size="small" color="primary" label="This browser" />
                ) : (
                  <Button size="small" color="error" onClick={() => void revoke(session.id)}>
                    Sign out
                  </Button>
                )}
              </Stack>
            ))}
          </Stack>
        )}
      </CardContent>
    </Card>
  );
}

/// What a restore changes, before it does.
export function RestoreSummary({ plan }: { plan: RestorePlan }) {
  const { changed_paths: paths, clients, profiles, applications } = plan;
  const nothing = paths.length === 0 && clients.length === 0 && profiles.length === 0 && applications === 0;
  return (
    <Stack sx={{ gap: 1.5 }}>
      <Typography variant="body2">
        Made on {new Date(plan.created_at_ms).toLocaleString()} by Pyroshine {plan.server}.
      </Typography>
      {nothing && <Typography variant="body2">This PC already has these settings.</Typography>}
      {paths.length > 0 && (
        <Box>
          <Typography variant="body2">
            {paths.length === 1 ? "One setting changes" : `${paths.length} settings change`} after a restart:
          </Typography>
          <Box component="ul" sx={{ m: 0, mt: 0.5, pl: 2.5, maxHeight: 180, overflow: "auto", fontFamily: "monospace", fontSize: 13 }}>
            {paths.map((path) => (
              <li key={path}>{path}</li>
            ))}
          </Box>
        </Box>
      )}
      {clients.length > 0 && (
        <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
          Name, permissions or stream settings change for: {clients.join(", ")}.
        </Typography>
      )}
      {profiles.length > 0 && (
        <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
          These profiles are added or change: {profiles.join(", ")}. Their files are not in a backup.
        </Typography>
      )}
      {plan.emptied_profiles.length > 0 && (
        <Alert severity="warning" sx={{ overflowWrap: "anywhere" }}>
          These profiles will empty themselves after each use again: {plan.emptied_profiles.join(", ")}. After the next use, the Steam sign-in, saves, settings and games
          that are in them now are deleted. That cannot be undone.
        </Alert>
      )}
      {plan.reassigned_clients.length > 0 && (
        <Alert severity="warning" sx={{ overflowWrap: "anywhere" }}>
          What these devices may use changes: {plan.reassigned_clients.join(", ")}. They get the profiles and Desktop Mode as in the backup, which can include this PC&apos;s
          own applications and desktop.
        </Alert>
      )}
      {applications > 0 && (
        <Typography variant="body2">
          {applications === 1 ? "One application is" : `${applications} applications are`} hidden from clients or shown again.
        </Typography>
      )}
      {plan.unknown_clients > 0 && (
        <Typography variant="body2" color="text.secondary">
          {plan.unknown_clients === 1 ? "One device" : `${plan.unknown_clients} devices`} in the backup {plan.unknown_clients === 1 ? "is" : "are"} not paired with this PC
          and stay{plan.unknown_clients === 1 ? "s" : ""} unpaired.
        </Typography>
      )}
      <Typography variant="body2" color="text.secondary">
        A backup can set the commands that Pyroshine runs. Only restore a file that you made. The current settings are kept on this PC first.
      </Typography>
    </Stack>
  );
}

function BackupCard() {
  const { notify } = useDaemon();
  const file = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState<{ backup: unknown; plan: RestorePlan } | null>(null);
  const [restart, setRestart] = useState(false);

  const run = async (work: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await work();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  const save = () =>
    run(async () => {
      const backup = await api.backup();
      const day = new Date(backup.created_at_ms).toISOString().slice(0, 10);
      download(new Blob([JSON.stringify(backup, null, 2)], { type: "application/json" }), `pyroshine-settings-${day}.json`);
    });
  const open = (chosen: File) =>
    run(async () => {
      let backup: unknown;
      try {
        backup = JSON.parse(await chosen.text());
      } catch {
        throw new Error("This is not a Pyroshine settings backup.");
      }
      setPending({ backup, plan: await api.checkBackup(backup) });
    });
  const restore = () =>
    run(async () => {
      if (!pending) return;
      try {
        const restored = await api.restoreBackup(pending.backup, pending.plan.revision);
        setRestart(restored.restart_required);
        notify("success", `Settings restored. The previous ones are in ${restored.copy}.`);
      } finally {
        setPending(null);
      }
    });

  return (
    <Card>
      <CardContent sx={{ p: { xs: 2, sm: 3 } }}>
        <Typography variant="h6" sx={{ mb: 0.5 }}>
          Settings backup
        </Typography>
        <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
          One file with the settings and applications, the hidden games, and each device's name, permissions and stream settings. It has no passwords
          or keys, and devices are not paired by it.
        </Typography>
        <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap" }}>
          <Button variant="contained" disabled={busy} onClick={() => void save()}>
            Save a backup
          </Button>
          <Button variant="outlined" disabled={busy} onClick={() => file.current?.click()}>
            Restore from a file
          </Button>
          <input
            ref={file}
            type="file"
            accept=".json,application/json"
            hidden
            aria-label="Settings backup file"
            onChange={(event) => {
              const chosen = event.target.files?.[0];
              // The same file can be chosen again.
              event.target.value = "";
              if (chosen) void open(chosen);
            }}
          />
        </Stack>
        {error && (
          <Alert severity="error" sx={{ mt: 2 }}>
            {error}
          </Alert>
        )}
        {restart && (
          <Alert severity="info" sx={{ mt: 2 }} action={<RestartButton />}>
            Restart Pyroshine to apply the restored settings.
          </Alert>
        )}
        <ConfirmDialog
          open={pending !== null}
          title="Restore these settings?"
          confirm={busy ? "Restoring…" : "Restore"}
          busy={busy}
          onConfirm={() => void restore()}
          onClose={() => setPending(null)}
        >
          {pending && <RestoreSummary plan={pending.plan} />}
        </ConfirmDialog>
      </CardContent>
    </Card>
  );
}

export function MaintenancePage({ navigate }: { navigate: (to: string) => void }) {
  const { server } = useDaemon();
  return (
    <>
      <PageHeader title="Maintenance" subtitle="Restart the service and manage access to this page." />
      <Stack sx={{ gap: 3 }}>
        <Card>
          <CardContent sx={{ p: { xs: 2, sm: 3 } }}>
            <Typography variant="h6" sx={{ mb: 2 }}>
              Service
            </Typography>
            {server && (
              <Facts
                rows={[
                  ["Version", server.version],
                  ["Running since", new Date(server.started_at_ms).toLocaleString()],
                  ["Configuration", server.config_path],
                  ["Process", String(server.pid)],
                ]}
              />
            )}
            <Alert severity="info" sx={{ my: 2 }}>
              Restart to apply saved settings. This ends any running stream. Pairings, settings and history are kept.
            </Alert>
            <Box sx={{ mb: 2 }}>
              <RestartButton variant="contained" />
            </Box>
            <Stack sx={{ gap: 1, maxWidth: 560 }}>
              <Typography variant="body2" color="text.secondary">
                Restart from a terminal:
              </Typography>
              <CopyableCommand command='sudo systemctl restart "pyroshine@$USER"' />
              <Typography variant="body2" color="text.secondary">
                Service log:
              </Typography>
              <CopyableCommand command='journalctl -u "pyroshine@$USER" -e' />
            </Stack>
            <Stack direction="row" sx={{ gap: 1, mt: 2, flexWrap: "wrap" }}>
              <Button variant="outlined" onClick={() => navigate("diagnostics")}>
                Support bundle and host checks
              </Button>
              <Button variant="outlined" onClick={() => navigate("history")}>
                Session history
              </Button>
              <Button variant="outlined" onClick={() => navigate("updates")}>
                Updates
              </Button>
            </Stack>
          </CardContent>
        </Card>
        <BackupCard />
        <PasswordCard />
        <SessionsCard />
      </Stack>
    </>
  );
}
