// The icon of a console: its letter, one of the server's icons, or a picture of one's own.

import { useEffect, useRef, useState, type ReactNode } from "react";
import Alert from "@mui/material/Alert";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import CircularProgress from "@mui/material/CircularProgress";
import Dialog from "@mui/material/Dialog";
import DialogActions from "@mui/material/DialogActions";
import DialogContent from "@mui/material/DialogContent";
import DialogTitle from "@mui/material/DialogTitle";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import AddPhotoAlternateOutlined from "@mui/icons-material/AddPhotoAlternateOutlined";
import DeleteOutline from "@mui/icons-material/DeleteOutlineOutlined";
import { api, errorMessage } from "../api/client";
import type { BuiltinIcon } from "../api/types";
import { isPicture, MAIN_CONSOLE } from "../state/consoles";
import { useDaemon } from "../state/daemon";
import { ConsoleBadge } from "./ConsoleParts";

/// The longest file that the server reads, in bytes.
export const MAX_PICTURE = 8 * 2 ** 20;

/// Why the file is not worth sending, or null.
export function fileProblem(file: { size: number }): string | null {
  return file.size > MAX_PICTURE ? "This file is too large. A picture for an icon can have 8 MB." : null;
}

/// One icon to choose. All of them are one group for the arrow keys.
function Choice({ label, checked, disabled, onChoose, children }: { label: string; checked: boolean; disabled: boolean; onChoose: () => void; children: ReactNode }) {
  return (
    <Box
      component="label"
      title={label}
      sx={{
        position: "relative",
        display: "inline-flex",
        cursor: disabled ? "default" : "pointer",
        borderRadius: "3px",
        outline: checked ? "2px solid" : "none",
        outlineColor: "text.primary",
        outlineOffset: 2,
        "&:has(input:focus-visible)": { outline: "2px solid", outlineColor: "primary.main", outlineOffset: 2 },
      }}
    >
      <Box
        component="input"
        type="radio"
        name="console-icon"
        aria-label={label}
        checked={checked}
        disabled={disabled}
        onChange={onChoose}
        sx={{ position: "absolute", inset: 0, width: "100%", height: "100%", m: 0, opacity: 0, cursor: "inherit" }}
      />
      {children}
    </Box>
  );
}

/// `builtin` is null while the icons load. `picture` is the uploaded one, also while another is chosen.
export function IconChoices({
  name,
  color,
  icon,
  builtin,
  picture,
  busy,
  onChange,
  onUpload,
}: {
  name: string;
  color: string | null;
  icon: string | undefined;
  builtin: BuiltinIcon[] | null;
  picture: string | undefined;
  busy: boolean;
  onChange: (icon: string | undefined) => void;
  onUpload: () => void;
}) {
  const unknown = icon !== undefined && !isPicture(icon) && builtin !== null && !builtin.some((one) => one.name === icon);
  return (
    <Stack sx={{ gap: 1.5, alignItems: "flex-start" }}>
      <Stack direction="row" sx={{ gap: 2, alignItems: "center" }}>
        <ConsoleBadge console={{ name, color, icon }} size={72} />
        <Typography variant="body2" color="text.secondary">
          {isPicture(icon) ? "Your own picture" : icon === undefined ? "The first letter of the name" : unknown ? "An icon of a newer version. This one shows the letter." : builtin?.find((one) => one.name === icon)?.label}
        </Typography>
      </Stack>
      <Box role="radiogroup" aria-label="Icon" sx={{ display: "flex", flexWrap: "wrap", gap: 1.25 }}>
        <Choice label="Letter" checked={icon === undefined} disabled={busy} onChoose={() => onChange(undefined)}>
          <ConsoleBadge console={{ name, color }} />
        </Choice>
        {builtin === null && <CircularProgress size={24} aria-label="Loading the icons" />}
        {builtin?.map((one) => (
          <Choice key={one.name} label={one.label} checked={icon === one.name} disabled={busy} onChoose={() => onChange(one.name)}>
            <ConsoleBadge console={{ name, color, icon: one.name }} />
          </Choice>
        ))}
        {picture && (
          <Choice label="Your own picture" checked={icon === picture} disabled={busy} onChoose={() => onChange(picture)}>
            <ConsoleBadge console={{ name, color, icon: picture }} />
          </Choice>
        )}
      </Box>
      <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap" }}>
        <Button size="small" variant="outlined" startIcon={<AddPhotoAlternateOutlined />} disabled={busy} onClick={onUpload}>
          {busy ? "Reading the picture…" : picture ? "Choose another picture" : "Your own picture"}
        </Button>
        {isPicture(icon) && (
          <Button size="small" startIcon={<DeleteOutline />} disabled={busy} onClick={() => onChange(undefined)}>
            Remove picture
          </Button>
        )}
      </Stack>
      <Typography variant="caption" color="text.secondary">
        A PNG, JPEG or WebP file with up to 8 MB. A square one fills the icon.
      </Typography>
    </Stack>
  );
}

export function IconPicker({ name, color, icon, onChange }: { name: string; color: string | null; icon: string | undefined; onChange: (icon: string | undefined) => void }) {
  const [builtin, setBuiltin] = useState<BuiltinIcon[] | null>(null);
  // It stays a choice after another one was tried.
  const [picture, setPicture] = useState(isPicture(icon) ? icon : undefined);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => {
    let current = true;
    api.consoleIcons().then(
      (icons) => current && setBuiltin(icons),
      (e) => {
        if (!current) return;
        setBuiltin([]);
        setError(errorMessage(e));
      },
    );
    return () => {
      current = false;
    };
  }, []);
  const upload = async (file: File) => {
    const wrong = fileProblem(file);
    setError(wrong);
    if (wrong) return;
    setBusy(true);
    try {
      const added = await api.addConsoleIcon(file);
      setPicture(added);
      onChange(added);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <input
        ref={input}
        type="file"
        accept="image/png,image/jpeg,image/webp"
        hidden
        aria-label="Picture for the icon"
        onChange={(event) => {
          const file = event.target.files?.[0];
          // The same file can be chosen again after a mistake.
          event.target.value = "";
          if (file) void upload(file);
        }}
      />
      <IconChoices name={name} color={color} icon={icon} builtin={builtin} picture={picture} busy={busy} onChange={onChange} onUpload={() => input.current?.click()} />
      {error && (
        <Alert severity="error" sx={{ mt: 1 }}>
          {error}
        </Alert>
      )}
    </>
  );
}

/// The Main console has no other settings.
export function MainIconDialog({ current, onClose }: { current: string | undefined; onClose: () => void }) {
  const daemon = useDaemon();
  const [icon, setIcon] = useState(current);
  const [busy, setBusy] = useState(false);
  const save = async () => {
    setBusy(true);
    try {
      await api.setMainConsoleIcon(icon ?? null);
      onClose();
    } catch (e) {
      daemon.notify("error", errorMessage(e));
      setBusy(false);
    }
  };
  return (
    <Dialog open onClose={busy ? undefined : onClose} maxWidth="sm" fullWidth>
      <DialogTitle>Icon of the {MAIN_CONSOLE}</DialogTitle>
      <DialogContent dividers>
        <IconPicker name={MAIN_CONSOLE} color={null} icon={icon} onChange={setIcon} />
      </DialogContent>
      <DialogActions sx={{ px: 3, py: 2 }}>
        <Button onClick={onClose} disabled={busy}>
          Cancel
        </Button>
        <Button variant="contained" disabled={busy || icon === current} onClick={() => void save()}>
          Save
        </Button>
      </DialogActions>
    </Dialog>
  );
}
