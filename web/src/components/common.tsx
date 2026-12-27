import { createContext, useContext, useState, type ReactNode } from "react";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Dialog from "@mui/material/Dialog";
import DialogActions from "@mui/material/DialogActions";
import DialogContent from "@mui/material/DialogContent";
import DialogContentText from "@mui/material/DialogContentText";
import DialogTitle from "@mui/material/DialogTitle";
import IconButton from "@mui/material/IconButton";
import Stack from "@mui/material/Stack";
import Tab from "@mui/material/Tab";
import Tabs from "@mui/material/Tabs";
import Tooltip from "@mui/material/Tooltip";
import Typography from "@mui/material/Typography";
import ContentCopy from "@mui/icons-material/ContentCopy";
import Check from "@mui/icons-material/Check";
import type { SessionPhase } from "../api/types";

/// Inside a tab of a page (Settings, Logs), a page's header is the tab's section header.
export const EmbeddedPage = createContext(false);

export function PageHeader({ title, subtitle, actions }: { title: string; subtitle?: ReactNode; actions?: ReactNode }) {
  const embedded = useContext(EmbeddedPage);
  return (
    <Stack direction="row" sx={{ alignItems: "flex-end", justifyContent: "space-between", mb: embedded ? 2 : 3, gap: 2, flexWrap: "wrap" }}>
      <Box sx={{ minWidth: 0, flex: "1 1 280px" }}>
        {embedded ? (
          // The tab names the section already; the heading stays for screen readers.
          <Typography component="h2" sx={{ position: "absolute", width: "1px", height: "1px", overflow: "hidden", clip: "rect(0 0 0 0)", whiteSpace: "nowrap" }}>
            {title}
          </Typography>
        ) : (
          <Typography variant="h4" component="h1" sx={{ overflowWrap: "anywhere" }}>
            {title}
          </Typography>
        )}
        {subtitle && (
          <Typography variant="body2" color="text.secondary" sx={{ mt: embedded ? 0 : 0.75, overflowWrap: "anywhere", maxWidth: "75ch" }}>
            {subtitle}
          </Typography>
        )}
      </Box>
      {actions && <Stack direction="row" sx={{ gap: 1, flexWrap: "wrap" }}>{actions}</Stack>}
    </Stack>
  );
}

/// A page with tabs (Settings, Logs): its title, the tabs, and the open tab's content.
export function TabbedPage<T extends string>({
  title,
  subtitle,
  tabs,
  current,
  onChange,
  children,
}: {
  title: string;
  subtitle: ReactNode;
  tabs: readonly { value: T; label: string; badge?: number }[];
  current: T;
  onChange: (tab: T) => void;
  children: ReactNode;
}) {
  return (
    <Box>
      <PageHeader title={title} subtitle={subtitle} />
      <Tabs
        value={current}
        onChange={(_, tab: T) => onChange(tab)}
        variant="scrollable"
        allowScrollButtonsMobile
        sx={{ mb: 3, borderBottom: 1, borderColor: "divider" }}
      >
        {tabs.map((tab) => (
          <Tab
            key={tab.value}
            value={tab.value}
            label={
              tab.badge ? (
                <Stack direction="row" sx={{ alignItems: "center", gap: 1 }}>
                  {tab.label}
                  <Box component="span" sx={{ px: 0.75, borderRadius: 1, fontSize: 12, fontWeight: 700, bgcolor: "primary.main", color: "primary.contrastText" }}>
                    {tab.badge}
                  </Box>
                </Stack>
              ) : (
                tab.label
              )
            }
          />
        ))}
      </Tabs>
      <EmbeddedPage.Provider value={true}>{children}</EmbeddedPage.Provider>
    </Box>
  );
}

export const phaseLabels: Record<SessionPhase, string> = {
  idle: "Ready",
  starting: "Starting",
  streaming: "Streaming",
  client_disconnected: "Client disconnected",
  reconnecting: "Reconnecting",
  stopping: "Ending session",
  error: "Error",
};

export const phaseColors: Record<SessionPhase, string> = {
  idle: "text.secondary",
  starting: "info.main",
  streaming: "success.main",
  client_disconnected: "warning.main",
  reconnecting: "info.main",
  stopping: "text.secondary",
  error: "error.main",
};

export function StatusDot({ phase, size = 12 }: { phase: SessionPhase; size?: number }) {
  const live = phase === "streaming" || phase === "starting" || phase === "reconnecting";
  return (
    <Box
      component="span"
      sx={{
        display: "inline-block",
        width: size,
        height: size,
        borderRadius: "50%",
        bgcolor: phaseColors[phase],
        boxShadow: live ? (theme) => `0 0 0 4px color-mix(in srgb, ${theme.vars?.palette.success.main ?? "green"} 20%, transparent)` : "none",
        animation: phase === "starting" || phase === "reconnecting" ? "pulse 1.4s ease-in-out infinite" : "none",
        "@keyframes pulse": { "50%": { opacity: 0.35 } },
        flexShrink: 0,
      }}
    />
  );
}

/// A command the user can copy (service management stays with the user).
export function CopyableCommand({ command }: { command: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <Stack
      direction="row"
      sx={{
        alignItems: "center",
        gap: 1,
        bgcolor: "action.hover",
        borderRadius: 2,
        pl: 1.5,
        pr: 0.5,
        py: 0.25,
        fontFamily: "monospace",
        fontSize: 13,
      }}
    >
      <Box component="code" sx={{ flexGrow: 1, overflowX: "auto", whiteSpace: "nowrap" }}>
        {command}
      </Box>
      <Tooltip title={copied ? "Copied" : "Copy"}>
        <IconButton
          size="small"
          aria-label="Copy command"
          onClick={() => {
            void navigator.clipboard?.writeText(command).then(() => {
              setCopied(true);
              setTimeout(() => setCopied(false), 1500);
            });
          }}
        >
          {copied ? <Check fontSize="small" /> : <ContentCopy fontSize="small" />}
        </IconButton>
      </Tooltip>
    </Stack>
  );
}

export function ConfirmDialog({
  open,
  title,
  children,
  confirm,
  destructive,
  busy,
  disabled,
  onConfirm,
  onClose,
}: {
  open: boolean;
  title: string;
  children: ReactNode;
  confirm: string;
  destructive?: boolean;
  busy?: boolean;
  /// It cannot be confirmed yet.
  disabled?: boolean;
  onConfirm: () => void;
  onClose: () => void;
}) {
  return (
    <Dialog open={open} onClose={busy ? undefined : onClose} maxWidth="xs" fullWidth>
      <DialogTitle>{title}</DialogTitle>
      <DialogContent>
        <DialogContentText component="div">{children}</DialogContentText>
      </DialogContent>
      <DialogActions sx={{ px: 3, pb: 2 }}>
        <Button onClick={onClose} disabled={busy}>
          Cancel
        </Button>
        <Button variant="contained" color={destructive ? "error" : "primary"} onClick={onConfirm} disabled={busy || disabled}>
          {confirm}
        </Button>
      </DialogActions>
    </Dialog>
  );
}

/// Label/value pairs in two columns.
/// Label and value rows. `dense` sizes the label column to its labels, for narrow side panels.
export function Facts({ rows, dense }: { rows: [string, ReactNode][]; dense?: boolean }) {
  return (
    <Box
      component="dl"
      sx={{ display: "grid", gridTemplateColumns: dense ? "max-content minmax(0, 1fr)" : "minmax(140px, max-content) 1fr", columnGap: dense ? 2.5 : 3, rowGap: 1.25, m: 0 }}
    >
      {rows.map(([label, value]) => (
        <Box key={label} sx={{ display: "contents" }}>
          <Typography component="dt" variant="body2" color="text.secondary">
            {label}
          </Typography>
          <Typography component="dd" variant="body2" sx={{ m: 0, minWidth: 0, overflowWrap: "anywhere" }}>
            {value}
          </Typography>
        </Box>
      ))}
    </Box>
  );
}

/// What the operator can do, as sent by the daemon. Text in backticks is a
/// command; each line of a multi-line hint is its own step.
export function Hint({ text }: { text: string }) {
  return (
    <Box sx={{ mt: 0.5 }}>
      {text.split("\n").map((line, index) => (
        <Typography key={index} variant="body2" color="text.secondary" sx={{ overflowWrap: "anywhere" }}>
          {line.split(/(`[^`]+`)/).map((part, partIndex) =>
            part.startsWith("`") && part.endsWith("`") && part.length > 2 ? (
              <Box
                key={partIndex}
                component="code"
                sx={{ fontFamily: "monospace", fontSize: "0.85em", bgcolor: "action.hover", borderRadius: 1, px: 0.5 }}
              >
                {part.slice(1, -1)}
              </Box>
            ) : (
              part
            ),
          )}
        </Typography>
      ))}
    </Box>
  );
}

