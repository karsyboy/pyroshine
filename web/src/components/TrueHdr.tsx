// The optional download of NVIDIA's TrueHDR runtime, in Settings beside the Auto HDR settings.

import { useEffect, useState } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import Checkbox from "@mui/material/Checkbox";
import Chip from "@mui/material/Chip";
import FormControlLabel from "@mui/material/FormControlLabel";
import LinearProgress from "@mui/material/LinearProgress";
import Link from "@mui/material/Link";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import { api, errorMessage } from "../api/client";
import type { TrueHdrStatus } from "../api/types";
import { useDaemon } from "../state/daemon";
import { TRUE_HDR, megabytes, trueHdrView } from "../state/trueHdr";
import { ConfirmDialog } from "./common";

/// What the administrator accepts before the download.
export function TrueHdrTerms({ status, accepted, onAccept }: { status: TrueHdrStatus; accepted: boolean; onAccept: (accepted: boolean) => void }) {
  return (
    <>
      <Typography variant="body2" sx={{ mb: 1.5 }}>
        This software is not part of Pyroshine. This PC downloads it ({megabytes(status.download_bytes)}) from NVIDIA's own server, {status.source}.
      </Typography>
      <Typography variant="body2">It is proprietary software of NVIDIA, and NVIDIA's license terms apply to it:</Typography>
      <Box component="ul" sx={{ mt: 0.5, mb: 1.5, pl: 3 }}>
        {status.terms.map((terms) => (
          <li key={terms.url}>
            <Link href={terms.url} target="_blank" rel="noopener noreferrer" variant="body2">
              {terms.title}
            </Link>
          </li>
        ))}
      </Box>
      <FormControlLabel
        control={<Checkbox checked={accepted} onChange={(event) => onAccept(event.target.checked)} />}
        label="I have read NVIDIA's license terms and accept them"
      />
    </>
  );
}

export function TrueHdrCard() {
  const { true_hdr: live, notify } = useDaemon();
  const [status, setStatus] = useState<TrueHdrStatus | null>(live);
  const [confirm, setConfirm] = useState<"download" | "remove" | null>(null);
  const [accepted, setAccepted] = useState(false);
  const [busy, setBusy] = useState(false);

  // No event tells that a stream loaded it.
  useEffect(() => {
    api.trueHdr().then(setStatus, () => {});
  }, []);
  useEffect(() => {
    if (live) setStatus(live);
  }, [live]);

  if (!status) return null;
  const view = trueHdrView(status);
  const run = async (action: () => Promise<TrueHdrStatus>) => {
    setBusy(true);
    try {
      // The download's events may be ahead of the answer, so they alone show how it goes.
      await action();
    } catch (e) {
      notify("error", errorMessage(e));
      api.trueHdr().then(setStatus, () => {});
    } finally {
      setBusy(false);
      setConfirm(null);
    }
  };
  const askToDownload = () => {
    setAccepted(false);
    setConfirm("download");
  };

  return (
    <Card component="section" aria-label={TRUE_HDR.label}>
      <CardContent>
        <Stack direction="row" sx={{ gap: 1.5, alignItems: "center", flexWrap: "wrap" }}>
          <Typography variant="subtitle1" component="h3" sx={{ fontWeight: 600 }}>
            {TRUE_HDR.label}
          </Typography>
          <Chip size="small" label={view.label} color={status.state === "installed" ? "success" : "default"} />
        </Stack>
        <Typography variant="body2" color="text.secondary" sx={{ mt: 0.5, mb: 1.5, maxWidth: "75ch" }}>
          Optional. With it, Auto HDR can use NVIDIA's conversion instead of Pyroshine's own. It needs an NVIDIA RTX graphics card.
        </Typography>
        <Stack sx={{ gap: 1.5, alignItems: "flex-start" }}>
          {status.custom_library && (
            <Alert severity="info" sx={{ alignSelf: "stretch" }}>
              The server is set up with a TrueHDR library of its own (MOONSHINE_TRUEHDR_LIBRARY) and uses that one.
            </Alert>
          )}
          {status.state === "failed" && status.reason && (
            <Alert severity="error" sx={{ alignSelf: "stretch", overflowWrap: "anywhere" }}>
              {status.reason}
            </Alert>
          )}
          {status.state === "installed" && status.reason && (
            <Alert severity="warning" sx={{ alignSelf: "stretch" }}>
              It is not used: {status.reason}
            </Alert>
          )}
          {view.percent !== undefined && (
            <LinearProgress
              sx={{ alignSelf: "stretch" }}
              aria-label={view.label}
              variant={view.percent === null ? "indeterminate" : "determinate"}
              value={view.percent ?? undefined}
            />
          )}
          <Typography variant="body2" sx={{ overflowWrap: "anywhere" }}>
            {view.detail}
          </Typography>
          {view.canDownload && (
            <Button variant="outlined" onClick={askToDownload} disabled={busy}>
              {status.state === "failed" ? "Try again" : "Download"}
            </Button>
          )}
          {view.canCancel && (
            <Button onClick={() => void run(api.cancelTrueHdr)} disabled={busy}>
              Cancel
            </Button>
          )}
          {status.state === "installed" && (
            <Button color="error" onClick={() => setConfirm("remove")} disabled={busy || !view.canRemove}>
              Remove
            </Button>
          )}
        </Stack>
      </CardContent>
      <ConfirmDialog
        open={confirm === "download"}
        title="Download NVIDIA's TrueHDR runtime?"
        confirm="Download"
        busy={busy}
        disabled={!accepted}
        onConfirm={() => void run(() => api.downloadTrueHdr(accepted))}
        onClose={() => setConfirm(null)}
      >
        <TrueHdrTerms status={status} accepted={accepted} onAccept={setAccepted} />
      </ConfirmDialog>
      <ConfirmDialog
        open={confirm === "remove"}
        title="Remove NVIDIA's TrueHDR runtime?"
        confirm="Remove"
        destructive
        busy={busy}
        onConfirm={() => void run(api.removeTrueHdr)}
        onClose={() => setConfirm(null)}
      >
        Its files are deleted. Auto HDR then uses Pyroshine's own conversion. You can download the runtime again later.
      </ConfirmDialog>
    </Card>
  );
}
