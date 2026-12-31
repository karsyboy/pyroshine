import { useState } from "react";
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
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import { api, errorMessage } from "../api/client";
import { HOST_PROFILE } from "../api/types";
import { useDaemon } from "../state/daemon";

/// How many digits a PIN has.
export const PIN_LENGTH = 4;

/// The button of a controller that types each digit on the number pad in the stream, as an Xbox
/// and as a PlayStation controller call it. The server has the same list (`Held::ACTIONS`).
export const DIGIT_BUTTONS: readonly { digit: string; xbox: string; playstation: string }[] = [
  { digit: "1", xbox: "X", playstation: "Square" },
  { digit: "2", xbox: "Y", playstation: "Triangle" },
  { digit: "3", xbox: "LB", playstation: "L1" },
  { digit: "4", xbox: "RB", playstation: "R1" },
  { digit: "5", xbox: "LT", playstation: "L2" },
  { digit: "6", xbox: "RT", playstation: "R2" },
  { digit: "7", xbox: "LS", playstation: "L3" },
  { digit: "8", xbox: "RS", playstation: "R3" },
  { digit: "9", xbox: "View", playstation: "Create" },
  { digit: "0", xbox: "Menu", playstation: "Options" },
];

/// What of `typed` is a PIN so far: its digits, and no more than a PIN has.
export function pinDigits(typed: string): string {
  return typed.replace(/[^0-9]/g, "").slice(0, PIN_LENGTH);
}

/// The buttons that type `pin` on a controller, in their order.
export function pinButtons(pin: string, controller: "xbox" | "playstation"): string[] {
  return [...pin].flatMap((digit) => DIGIT_BUTTONS.filter((button) => button.digit === digit).map((button) => button[controller]));
}

/// The number pad of the stream in small: each digit with its button.
export function DigitButtons() {
  return (
    <Box component="table" aria-label="The button of a controller for each digit" sx={{ borderCollapse: "collapse", width: "100%", "& th, & td": { textAlign: "left", py: 0.25, pr: 2, typography: "body2" } }}>
      <thead>
        <tr>
          <th scope="col">Digit</th>
          <th scope="col">Xbox</th>
          <th scope="col">PlayStation</th>
        </tr>
      </thead>
      <tbody>
        {DIGIT_BUTTONS.map((button) => (
          <tr key={button.digit}>
            <td>{button.digit}</td>
            <td>{button.xbox}</td>
            <td>{button.playstation}</td>
          </tr>
        ))}
      </tbody>
    </Box>
  );
}

/// What the dialog says and asks, without its frame.
export function PinForm({ main, hasPin, pin, shown, busy, onPin, onShown }: { main: boolean; hasPin: boolean; pin: string; shown: boolean; busy?: boolean; onPin: (pin: string) => void; onShown: (shown: boolean) => void }) {
  return (
    <Stack sx={{ gap: 2 }}>
      <Typography variant="body2">
        Whoever starts something in this profile types the PIN in the stream first, with a controller, a keyboard or a finger. What already runs is not asked for it again.
        {main && " Desktop Mode does not ask for it: choose under Desktop Mode which devices may have that."}
      </Typography>
      <TextField
        label={hasPin ? "New PIN" : "PIN"}
        value={pin}
        type={shown ? "text" : "password"}
        autoFocus
        disabled={busy}
        onChange={(event) => onPin(pinDigits(event.target.value))}
        helperText={`${PIN_LENGTH} digits`}
        slotProps={{ htmlInput: { inputMode: "numeric", autoComplete: "new-password", maxLength: PIN_LENGTH, "aria-label": hasPin ? "New PIN" : "PIN" } }}
      />
      <FormControlLabel control={<Checkbox checked={shown} onChange={(event) => onShown(event.target.checked)} />} label="Show the PIN" />
      {shown && pin.length > 0 && (
        <Typography variant="body2" color="text.secondary">
          On a controller: {pinButtons(pin, "xbox").join(", ")} (PlayStation: {pinButtons(pin, "playstation").join(", ")})
        </Typography>
      )}
      <Typography variant="body2" color="text.secondary">
        On the number pad in the stream, every digit is also a button of the controller:
      </Typography>
      <DigitButtons />
      <Typography variant="body2" color="text.secondary">
        A PIN keeps the people of a household out of each other's profiles. After five wrong PINs in a row, each further try waits a minute. Pyroshine does not store the PIN itself, only what it needs to check one, and leaves that out of backups.
      </Typography>
    </Stack>
  );
}

/// Set, change or remove the PIN of the profile `id`, or of the Main profile with `HOST_PROFILE`.
export function PinDialog({ id, label, hasPin, onClose }: { id: string; label: string; hasPin: boolean; onClose: () => void }) {
  const daemon = useDaemon();
  const [pin, setPin] = useState("");
  const [shown, setShown] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const save = async (next: string | null) => {
    setBusy(true);
    setError(null);
    try {
      await api.setProfilePin(id, next);
      const name = label.charAt(0).toUpperCase() + label.slice(1);
      daemon.notify("success", next === null ? `${name} has no PIN any more.` : `${name} asks for its PIN from the next start on.`);
      onClose();
    } catch (e) {
      setError(errorMessage(e));
      setBusy(false);
    }
  };
  return (
    <Dialog open onClose={busy ? undefined : onClose} maxWidth="xs" fullWidth>
      <DialogTitle>PIN of {label}</DialogTitle>
      <DialogContent dividers>
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (pin.length === PIN_LENGTH && !busy) void save(pin);
          }}
        >
          <PinForm main={id === HOST_PROFILE} hasPin={hasPin} pin={pin} shown={shown} busy={busy} onPin={setPin} onShown={setShown} />
        </form>
        {error && (
          <Alert severity="error" sx={{ mt: 2 }}>
            {error}
          </Alert>
        )}
      </DialogContent>
      <DialogActions sx={{ px: 3, py: 2 }}>
        {hasPin && (
          <Button color="error" disabled={busy} onClick={() => void save(null)} sx={{ mr: "auto" }}>
            Remove PIN
          </Button>
        )}
        <Button onClick={onClose} disabled={busy}>
          Cancel
        </Button>
        <Button variant="contained" disabled={busy || pin.length !== PIN_LENGTH} onClick={() => void save(pin)}>
          {hasPin ? "Change PIN" : "Set PIN"}
        </Button>
      </DialogActions>
    </Dialog>
  );
}
