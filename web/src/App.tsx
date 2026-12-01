import { useState } from "react";
import Alert from "@mui/material/Alert";
import Badge from "@mui/material/Badge";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import ButtonBase from "@mui/material/ButtonBase";
import CircularProgress from "@mui/material/CircularProgress";
import Divider from "@mui/material/Divider";
import Drawer from "@mui/material/Drawer";
import IconButton from "@mui/material/IconButton";
import ListItemText from "@mui/material/ListItemText";
import Menu from "@mui/material/Menu";
import MenuItem from "@mui/material/MenuItem";
import Snackbar from "@mui/material/Snackbar";
import Stack from "@mui/material/Stack";
import Tooltip from "@mui/material/Tooltip";
import Typography from "@mui/material/Typography";
import useMediaQuery from "@mui/material/useMediaQuery";
import { useColorScheme, useTheme } from "@mui/material/styles";
import MenuIcon from "@mui/icons-material/Menu";
import NotificationsNone from "@mui/icons-material/NotificationsNone";
import { useAuth } from "./state/auth";
import { useDaemon, useNow } from "./state/daemon";
import { parse, useRoute, type Page } from "./state/route";
import { DashboardPage } from "./pages/Dashboard";
import { ClientsPage } from "./pages/Clients";
import { LibraryPage } from "./pages/Library";
import { PlayPage } from "./pages/Play";
import { SettingsHub } from "./pages/SettingsHub";
import { LogsHub } from "./pages/LogsHub";
import { SignInPage } from "./pages/SignIn";
import { Unavailable } from "./components/Unavailable";
import { Banner } from "./components/Banner";
import { Guide, guideAtStart } from "./components/Guide";
import { phaseLabels, phaseColors } from "./components/common";
import { DISPLAY_FONT, MONO_FONT, NIGHT, PIXEL_CORNERS, PIXEL_CORNERS_SMALL, insetRing } from "./theme";
import { relative, uptime } from "./util/format";

const destinations: { page: Page; label: string }[] = [
  { page: "dashboard", label: "Home" },
  { page: "play", label: "Play" },
  { page: "clients", label: "Clients" },
  { page: "library", label: "Applications" },
  { page: "settings", label: "Settings" },
  { page: "logs", label: "Logs" },
];

const titles = Object.fromEntries(destinations.map(({ page, label }) => [page, label])) as Record<Page, string>;

interface NavigationProps {
  page: Page;
  navigate: (to: string) => void;
  badges: Partial<Record<Page, number>>;
}

/// The page list, Moonshine style: a pixel dot by each name, a four-point star on the open page
/// (like the stars in the banner) and a count where something waits.
function Navigation({ page, navigate, badges, onNavigate, onGuide }: NavigationProps & { onNavigate?: () => void; onGuide: () => void }) {
  const daemon = useDaemon();
  const now = useNow(60_000);
  return (
    <Stack component="nav" aria-label="Pyroshine" sx={{ gap: 0.5 }} data-guide="pages">
      {destinations.map(({ page: target, label }) => {
        const selected = target === page;
        const count = badges[target] ?? 0;
        return (
          <ButtonBase
            key={target}
            onClick={() => {
              onNavigate?.();
              navigate(target);
            }}
            aria-current={selected ? "page" : undefined}
            sx={(theme) => ({
              position: "relative",
              justifyContent: "flex-start",
              gap: 1,
              pl: 3.5,
              pr: 1.5,
              py: 1,
              clipPath: PIXEL_CORNERS,
              fontSize: "0.95rem",
              fontWeight: 500,
              color: selected ? "text.primary" : "text.secondary",
              bgcolor: selected ? "background.raised" : "transparent",
              transition: "background-color .12s, color .12s",
              "&:hover": { bgcolor: "background.raised", color: "text.primary" },
              "&.Mui-focusVisible": { boxShadow: insetRing(theme.vars!.palette.primary.main) },
              "&::before": {
                content: '""',
                position: "absolute",
                left: 13,
                top: "50%",
                width: 2,
                height: 2,
                mt: "-1px",
                bgcolor: selected ? "primary.main" : "divider",
                boxShadow: selected ? star(theme.vars!.palette.primary.main) : "none",
              },
            })}
          >
            <Box component="span" sx={{ flexGrow: 1, textAlign: "left" }}>
              {label}
            </Box>
            {count > 0 && (
              <Box
                component="span"
                sx={{
                  minWidth: 18,
                  px: 0.625,
                  clipPath: PIXEL_CORNERS_SMALL,
                  fontFamily: MONO_FONT,
                  fontSize: 11,
                  lineHeight: "16px",
                  textAlign: "center",
                  bgcolor: "primary.main",
                  color: "primary.contrastText",
                }}
              >
                {count}
              </Box>
            )}
          </ButtonBase>
        );
      })}
      {daemon.server && (
        <>
          <Divider sx={{ my: 2 }} />
          <Typography variant="body2" color="text.secondary" sx={{ px: 1.5 }}>
            Pyroshine {daemon.server.version}
            <br />
            Up {uptime(now - daemon.server.started_at_ms)}
          </Typography>
          <Button
            size="small"
            variant="text"
            color="inherit"
            onClick={() => {
              onNavigate?.();
              onGuide();
            }}
            sx={{ alignSelf: "flex-start", mt: 1, color: "text.secondary" }}
          >
            Guide
          </Button>
        </>
      )}
    </Stack>
  );
}

/// Auto, light or dark, like Moonshine's header toggle.
function SchemeToggle() {
  const { mode, setMode } = useColorScheme();
  const order = ["system", "light", "dark"] as const;
  const current = mode ?? "system";
  const label = current === "system" ? "auto" : current;
  return (
    <Tooltip title="Color scheme: auto follows this device">
      <ButtonBase
        onClick={() => setMode(order[(order.indexOf(current) + 1) % order.length])}
        aria-label={`Color scheme: ${label}`}
        sx={headerButton}
      >
        {label}
      </ButtonBase>
    </Tooltip>
  );
}

/** A four-point pixel star around a 2-pixel dot. */
const star = (color: string) =>
  [[0, -2], [0, 2], [-2, 0], [2, 0], [0, -4], [0, 4], [-4, 0], [4, 0]].map(([x, y]) => `${x}px ${y}px 0 ${color}`).join(", ");

/** The masthead sits on the night banner in both schemes, so its tools use fixed colors. */
const headerButton = {
  height: 34,
  minWidth: 34,
  px: 1.25,
  clipPath: PIXEL_CORNERS,
  fontFamily: DISPLAY_FONT,
  fontSize: 15,
  color: "#eeeaff",
  bgcolor: "rgba(23, 18, 51, 0.82)",
  transition: "background-color .12s",
  "&:hover": { bgcolor: "rgba(46, 39, 89, 0.95)" },
  "&.Mui-focusVisible": { boxShadow: insetRing(NIGHT.ember) },
} as const;

/// Pairing requests, an update and the latest server events, behind a bell.
function Notifications({ navigate }: { navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const [anchor, setAnchor] = useState<HTMLElement | null>(null);
  const pending = daemon.pairing?.requests.filter((request) => !request.approved) ?? [];
  const update = daemon.update?.update_available && !daemon.update.dismissed ? daemon.update : null;
  const events = [...daemon.events].reverse().slice(0, 5);
  const count = pending.length + (update ? 1 : 0);
  const go = (to: string) => {
    setAnchor(null);
    navigate(to);
  };
  return (
    <>
      <ButtonBase data-guide="notifications" aria-label={`Notifications${count ? `: ${count} waiting` : ""}`} onClick={(event) => setAnchor(event.currentTarget)} sx={headerButton}>
        <Badge color="primary" badgeContent={count} max={9}>
          <NotificationsNone fontSize="small" />
        </Badge>
      </ButtonBase>
      <Menu anchorEl={anchor} open={anchor !== null} onClose={() => setAnchor(null)} slotProps={{ paper: { sx: { width: 360, maxWidth: "calc(100vw - 32px)" } } }}>
        {pending.map((request) => (
          <MenuItem key={request.request} onClick={() => go(`clients?request=${request.request}`)}>
            <ListItemText primary="Pairing request" secondary={`${request.requester} asks to pair. Enter its PIN on the Clients page.`} slotProps={{ secondary: { sx: { whiteSpace: "normal" } } }} />
          </MenuItem>
        ))}
        {update && (
          <MenuItem onClick={() => go("settings?tab=updates")}>
            <ListItemText primary={`Pyroshine ${update.latest?.version ?? ""} is available`} secondary="See what is new on the Updates tab." />
          </MenuItem>
        )}
        {events.map((event) => (
          <MenuItem key={`${event.at_ms}-${event.code}`} onClick={() => go("logs")}>
            <ListItemText
              primary={event.message}
              secondary={relative(event.at_ms)}
              slotProps={{ primary: { sx: { whiteSpace: "normal", color: event.level === "info" ? "text.primary" : `${event.level}.main` } } }}
            />
          </MenuItem>
        ))}
        {pending.length === 0 && !update && events.length === 0 && (
          <MenuItem disabled>
            <ListItemText primary="Nothing new" />
          </MenuItem>
        )}
      </Menu>
    </>
  );
}

/// The banner's text: the wordmark, the server's name and its state.
function Masthead({ compact, onMenu, navigate }: { compact: boolean; onMenu?: () => void; navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const phase = daemon.session?.phase ?? "idle";
  return (
    <>
      <Stack direction="row" sx={{ position: "absolute", top: compact ? 12 : 16, right: 16, gap: 1 }}>
        <SchemeToggle />
        <Notifications navigate={navigate} />
      </Stack>
      <Stack direction="row" sx={{ position: "absolute", left: { xs: 12, md: 28 }, bottom: compact ? 14 : 30, alignItems: "flex-end", gap: 1 }}>
        {onMenu && (
          <IconButton aria-label="Open navigation" onClick={onMenu} sx={{ ...headerButton, px: 0, mb: 0.5 }}>
            <MenuIcon />
          </IconButton>
        )}
        <Box>
          <Typography
            component="div"
            sx={{
              fontFamily: DISPLAY_FONT,
              fontWeight: 700,
              fontSize: compact ? 34 : 54,
              lineHeight: 1,
              color: NIGHT.ember,
              textShadow: "0 3px 0 #5a1d00, 0 0 18px rgba(255, 138, 61, 0.35)",
            }}
          >
            pyroshine
          </Typography>
          {daemon.server && (
            <Stack direction="row" sx={{ alignItems: "center", gap: 1, mt: 1, fontFamily: DISPLAY_FONT, fontSize: compact ? 14 : 17 }}>
              <span>{daemon.server.name}</span>
              <Box
                component="span"
                sx={{
                  display: "inline-flex",
                  alignItems: "center",
                  gap: 0.75,
                  px: 1,
                  py: 0.25,
                  borderRadius: 4,
                  fontFamily: "body1.fontFamily",
                  fontSize: 13,
                  bgcolor: "rgba(14, 10, 31, 0.75)",
                  border: "1px solid rgba(169, 156, 240, 0.25)",
                }}
              >
                <Box component="span" sx={{ width: 8, height: 8, borderRadius: "50%", bgcolor: phaseColors[phase] }} />
                {phase === "streaming" ? "Live" : phaseLabels[phase]}
              </Box>
            </Stack>
          )}
        </Box>
      </Stack>
    </>
  );
}

function Content({ page, params, navigate }: { page: Page; params: URLSearchParams; navigate: (to: string) => void }) {
  const daemon = useDaemon();
  if (!daemon.loaded) {
    return (
      <Stack sx={{ alignItems: "center", pt: 12 }}>
        <CircularProgress aria-label="Connecting to Pyroshine" />
      </Stack>
    );
  }
  if (!daemon.connected && !daemon.server) return <Unavailable title={titles[page]} />;
  switch (page) {
    case "play":
      return <PlayPage />;
    case "clients":
      return <ClientsPage request={params.get("request")} />;
    case "library":
      return <LibraryPage navigate={navigate} />;
    case "settings":
      return <SettingsHub params={params} navigate={navigate} />;
    case "logs":
      return <LogsHub params={params} navigate={navigate} />;
    default:
      return <DashboardPage navigate={navigate} />;
  }
}

export function App() {
  const auth = useAuth();
  const [route, navigate] = useRoute();
  const daemon = useDaemon();
  const theme = useTheme();
  const wide = useMediaQuery(theme.breakpoints.up("md"));
  const [drawer, setDrawer] = useState(false);
  // Opens by itself only on Home: a link to another page (a pairing notification) must not be
  // taken over by the tour.
  const [guide, setGuide] = useState(() => guideAtStart() && parse(window.location.hash).page === "dashboard");

  if (!auth.state?.authenticated) return <SignInPage />;

  const pending = daemon.pairing?.requests.filter((request) => !request.approved).length ?? 0;
  const updateWaiting = daemon.update?.update_available && !daemon.update.dismissed ? 1 : 0;
  const badges: Partial<Record<Page, number>> = { clients: pending, settings: updateWaiting };
  // A tab left open across an upgrade runs the old page against the new server.
  const stale = daemon.server && daemon.server.version !== "test" && __APP_VERSION__ !== daemon.server.version;
  const assets = daemon.web?.assets_version;
  const live = daemon.session?.phase === "streaming";
  document.title = `${titles[route.page]} · Pyroshine`;

  const touring = guide && daemon.loaded && daemon.server !== null;
  return (
    <>
    <Box sx={{ minHeight: "100vh", bgcolor: "background.default" }} inert={touring}>
      <Banner live={live} compact={!wide}>
        <Masthead compact={!wide} navigate={navigate} onMenu={wide ? undefined : () => setDrawer(true)} />
      </Banner>
      {!wide && (
        <Drawer open={drawer} onClose={() => setDrawer(false)}>
          <Box sx={{ width: 260, p: 2 }}>
            <Navigation page={route.page} navigate={navigate} badges={badges} onNavigate={() => setDrawer(false)} onGuide={() => setGuide(true)} />
          </Box>
        </Drawer>
      )}
      <Box sx={{ display: "flex", gap: 4, maxWidth: 1480, mx: "auto", px: { xs: 2, md: 4 }, py: { xs: 2, md: 3 } }}>
        {wide && (
          <Box sx={{ width: 220, flexShrink: 0 }}>
            <Box sx={{ position: "sticky", top: 24 }}>
              <Navigation page={route.page} navigate={navigate} badges={badges} onGuide={() => setGuide(true)} />
            </Box>
          </Box>
        )}
        <Box component="main" sx={{ flexGrow: 1, minWidth: 0, maxWidth: 1240 }}>
          {daemon.restarting && (
            <Alert severity="info" icon={<CircularProgress size={18} />} sx={{ mb: 2 }}>
              Pyroshine is restarting. This page reconnects when it is back.
            </Alert>
          )}
          {!daemon.restarting && daemon.reconnecting && daemon.server && (
            <Alert severity="warning" icon={<CircularProgress size={18} />} sx={{ mb: 2 }}>
              Connection to Pyroshine lost; reconnecting. What this page shows may be out of date.
            </Alert>
          )}
          {stale && (
            <Alert
              severity="warning"
              sx={{ mb: 2 }}
              action={
                <Button color="inherit" size="small" onClick={() => window.location.reload()}>
                  Reload
                </Button>
              }
            >
              {assets && assets !== daemon.server?.version
                ? `The installed web interface is for Pyroshine ${assets}, but the server runs ${daemon.server?.version}. Install matching packages.`
                : `This page is from Pyroshine ${__APP_VERSION__}; the server now runs ${daemon.server?.version}. Reload to use the matching page.`}
            </Alert>
          )}
          <Content page={route.page} params={route.params} navigate={navigate} />
        </Box>
      </Box>
      <Stack sx={{ position: "fixed", bottom: 16, left: 16, right: { xs: 16, md: "auto" }, gap: 1, zIndex: 1400 }}>
        {daemon.notices.map((notice) => (
          <Snackbar key={notice.id} open autoHideDuration={7000} onClose={() => daemon.dismiss(notice.id)} sx={{ position: "static" }}>
            <Alert severity={notice.severity} variant="filled" onClose={() => daemon.dismiss(notice.id)} sx={{ minWidth: { md: 320 }, width: "100%" }}>
              {notice.message}
            </Alert>
          </Snackbar>
        ))}
      </Stack>
    </Box>
    {touring && (
      <Guide onClose={() => setGuide(false)} navigate={navigate} current={window.location.hash.replace(/^#\/?/, "") || "dashboard"} />
    )}
    </>
  );
}
