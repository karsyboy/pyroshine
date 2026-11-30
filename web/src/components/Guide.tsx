import { useState } from "react";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CardContent from "@mui/material/CardContent";
import IconButton from "@mui/material/IconButton";
import Link from "@mui/material/Link";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import Close from "@mui/icons-material/Close";

/** A guide for new operators, like upstream Moonshine's control-panel tour: what each page does,
 * in the order a first stream needs it. Hidden once dismissed, in this browser. */
export const GUIDE_STEPS: { title: string; text: string; page: string }[] = [
  {
    title: "Pair a device",
    text: "Select this computer in Moonlight or Pyrolight. It shows a PIN: enter it on the Clients page. Clients also lists and renames the paired devices.",
    page: "clients",
  },
  {
    title: "Choose the applications",
    text: "Applications lists what clients can start: Steam and other launchers are scanned automatically. Hide what clients should not see, or add your own commands.",
    page: "library",
  },
  {
    title: "Play in this browser",
    text: "Play streams an application to this browser, with a gamepad, the microphone and an on-screen controller, without installing a client.",
    page: "play",
  },
  {
    title: "Watch the stream",
    text: "The Dashboard shows which device streams which application, with live latency, bitrate and frame rate. You can end the session here.",
    page: "dashboard",
  },
  {
    title: "Fix problems",
    text: "Diagnostics shows the startup checks, recent events and the GPU's load, and downloads a redacted support bundle for a bug report.",
    page: "diagnostics",
  },
  {
    title: "Tune the server",
    text: "Settings edits config.toml: each setting says whether it applies now, at the next stream or after a restart.",
    page: "settings",
  },
];

const STORAGE_KEY = "pyroshine-guide-hidden";

function hiddenInThisBrowser(): boolean {
  try {
    return window.localStorage.getItem(STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

function rememberHidden(hidden: boolean) {
  try {
    if (hidden) window.localStorage.setItem(STORAGE_KEY, "1");
    else window.localStorage.removeItem(STORAGE_KEY);
  } catch {
    /* Private mode: it shows again on the next visit. */
  }
}

export function GuideCard({ navigate }: { navigate: (to: string) => void }) {
  const [hidden, setHidden] = useState(hiddenInThisBrowser);
  if (hidden) {
    return (
      <Box sx={{ mb: 2, textAlign: "right" }}>
        <Button
          size="small"
          onClick={() => {
            rememberHidden(false);
            setHidden(false);
          }}
        >
          Show the guide
        </Button>
      </Box>
    );
  }
  return (
    <Card variant="outlined" sx={{ mb: 3 }} component="section" aria-labelledby="guide-title">
      <CardContent>
        <Stack direction="row" sx={{ alignItems: "center", justifyContent: "space-between", mb: 1 }}>
          <Typography id="guide-title" variant="h6" component="h2">
            Getting started
          </Typography>
          <IconButton
            aria-label="Hide the guide"
            onClick={() => {
              rememberHidden(true);
              setHidden(true);
            }}
          >
            <Close />
          </IconButton>
        </Stack>
        <Box component="ol" sx={{ m: 0, pl: 3, display: "grid", gap: 1 }}>
          {GUIDE_STEPS.map((step) => (
            <li key={step.page}>
              <Link component="button" variant="body1" onClick={() => navigate(step.page)} sx={{ fontWeight: 500 }}>
                {step.title}
              </Link>
              <Typography variant="body2" color="text.secondary">
                {step.text}
              </Typography>
            </li>
          ))}
        </Box>
      </CardContent>
    </Card>
  );
}
