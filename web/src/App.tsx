import { Component, useState, type ReactNode } from "react";
import Alert from "@mui/material/Alert";
import Badge from "@mui/material/Badge";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import ButtonBase from "@mui/material/ButtonBase";
import CircularProgress from "@mui/material/CircularProgress";
import Divider from "@mui/material/Divider";
import ListItemText from "@mui/material/ListItemText";
import Menu from "@mui/material/Menu";
import MenuItem from "@mui/material/MenuItem";
import Snackbar from "@mui/material/Snackbar";
import Stack from "@mui/material/Stack";
import Tooltip from "@mui/material/Tooltip";
import Typography from "@mui/material/Typography";
import useMediaQuery from "@mui/material/useMediaQuery";
import { useColorScheme, useTheme } from "@mui/material/styles";
import AppsIcon from "@mui/icons-material/Apps";
import ArticleOutlined from "@mui/icons-material/ArticleOutlined";
import DevicesOther from "@mui/icons-material/DevicesOther";
import HomeOutlined from "@mui/icons-material/HomeOutlined";
import SettingsOutlined from "@mui/icons-material/SettingsOutlined";
import SportsEsportsOutlined from "@mui/icons-material/SportsEsportsOutlined";
import VideogameAssetOutlined from "@mui/icons-material/VideogameAssetOutlined";
import NotificationsNone from "@mui/icons-material/NotificationsNone";
import { useAuth } from "./state/auth";
import { useDaemon, useNow } from "./state/daemon";
import { useRoute, type Page } from "./state/route";
import { DashboardPage } from "./pages/Dashboard";
import { ClientsPage } from "./pages/Clients";
import { ProfilesPage } from "./pages/Profiles";
import { LibraryPage } from "./pages/Library";
import { PlayPage } from "./pages/Play";
import { SettingsHub } from "./pages/SettingsHub";
import { LogsHub } from "./pages/LogsHub";
import { SignInPage } from "./pages/SignIn";
import { Unavailable } from "./components/Unavailable";
import { Banner } from "./components/Banner";
import { phaseLabels, phaseColors } from "./components/common";
import { DISPLAY_FONT, MONO_FONT, NIGHT, PIXEL_CORNERS, PIXEL_CORNERS_SMALL, insetRing } from "./theme";
import { relative, uptime } from "./util/format";

const destinations: { page: Page; label: string; short?: string; icon: typeof HomeOutlined }[] = [
  { page: "dashboard", label: "Home", icon: HomeOutlined },
  { page: "play", label: "Play", icon: SportsEsportsOutlined },
  { page: "clients", label: "Clients", icon: DevicesOther },
  { page: "profiles", label: "Profiles", icon: VideogameAssetOutlined },
  { page: "library", label: "Applications", short: "Apps", icon: AppsIcon },
  { page: "settings", label: "Settings", icon: SettingsOutlined },
  { page: "logs", label: "Logs", icon: ArticleOutlined },
];

const titles = Object.fromEntries(destinations.map(({ page, label }) => [page, label])) as Record<Page, string>;

interface NavigationProps {
  page: Page;
  navigate: (to: string) => void;
  badges: Partial<Record<Page, number>>;
}

/// The page list, Moonshine style: a pixel dot by each name, a four-point star on the open page
/// (like the stars in the banner) and a count where something waits.
function Navigation({ page, navigate, badges }: NavigationProps) {
  const daemon = useDaemon();
  const now = useNow(60_000);
  return (
    <Stack component="nav" aria-label="Pyroshine" sx={{ gap: 0.5 }}>
      {destinations.map(({ page: target, label }) => {
        const selected = target === page;
        const count = badges[target] ?? 0;
        return (
          <ButtonBase
            key={target}
            onClick={() => navigate(target)}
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
        </>
      )}
    </Stack>
  );
}

/// The page list on phones and tablets: a bar at the bottom, in reach of the thumb. It stays below
/// the stream (z-index 100).
function BottomNavigation({ page, navigate, badges }: NavigationProps) {
  return (
    <Box
      component="nav"
      aria-label="Pyroshine"
      sx={{
        position: "fixed",
        left: 0,
        right: 0,
        bottom: 0,
        zIndex: 50,
        display: "flex",
        height: "var(--bottom-nav)",
        pb: "env(safe-area-inset-bottom)",
        pl: "env(safe-area-inset-left)",
        pr: "env(safe-area-inset-right)",
        bgcolor: "background.paper",
        borderTop: 1,
        borderColor: "divider",
      }}
    >
      {destinations.map(({ page: target, label, short, icon: Icon }) => {
        const selected = target === page;
        return (
          <ButtonBase
            key={target}
            onClick={() => {
              if (selected) window.scrollTo({ top: 0, behavior: "smooth" });
              else navigate(target);
            }}
            aria-label={label}
            aria-current={selected ? "page" : undefined}
            sx={(theme) => ({
              flex: "1 1 0",
              minWidth: 0,
              flexDirection: "column",
              gap: 0.25,
              fontSize: 11,
              fontWeight: selected ? 600 : 500,
              color: selected ? "primary.main" : "text.secondary",
              "&.Mui-focusVisible": { boxShadow: insetRing(theme.vars!.palette.primary.main) },
            })}
          >
            <Badge color="primary" badgeContent={badges[target] ?? 0} max={9}>
              <Icon sx={{ fontSize: 24 }} />
            </Badge>
            {short ?? label}
          </ButtonBase>
        );
      })}
    </Box>
  );
}

/// A page that fails shows this instead of taking the whole app down: from the home screen there may
/// be no browser button to reload it.
class PageBoundary extends Component<{ children: ReactNode }, { error: Error | null }> {
  override state = { error: null as Error | null };
  static getDerivedStateFromError(error: Error) {
    return { error };
  }
  override render() {
    if (!this.state.error) return this.props.children;
    return (
      <Alert
        severity="error"
        action={
          <Button color="inherit" size="small" onClick={() => window.location.reload()}>
            Reload
          </Button>
        }
      >
        This page stopped working: {this.state.error.message || "unknown error"}. Reload it, or open another page.
      </Alert>
    );
  }
}

/// Auto, light or dark, like Moonshine's header toggle.
function SchemeToggle() {
  const { mode, setMode } = useColorScheme();
  const order = ["system", "light", "dark"] as const;
  const current = mode ?? "system";
  const label = current === "system" ? "auto" : current;
  return (
    <Tooltip title="Color scheme (auto matches your device)">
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
  height: { xs: 44, md: 34 },
  minWidth: { xs: 44, md: 34 },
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
      <ButtonBase aria-label={`Notifications${count ? `: ${count} waiting` : ""}`} onClick={(event) => setAnchor(event.currentTarget)} sx={headerButton}>
        <Badge color="primary" badgeContent={count} max={9}>
          <NotificationsNone fontSize="small" />
        </Badge>
      </ButtonBase>
      <Menu anchorEl={anchor} open={anchor !== null} onClose={() => setAnchor(null)} slotProps={{ paper: { sx: { width: 360, maxWidth: "calc(100vw - 32px)" } } }}>
        {pending.map((request) => (
          <MenuItem key={request.request} onClick={() => go(`clients?request=${request.request}`)}>
            <ListItemText primary="Pairing request" secondary={`${request.requester} wants to pair. Enter its PIN on the Clients page.`} slotProps={{ secondary: { sx: { whiteSpace: "normal" } } }} />
          </MenuItem>
        ))}
        {update && (
          <MenuItem onClick={() => go("settings?tab=updates")}>
            <ListItemText primary={`Pyroshine ${update.latest?.version ?? ""} is available`} secondary="See the Updates tab for details." />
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
function Masthead({ compact, navigate }: { compact: boolean; navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const phase = daemon.session?.phase ?? "idle";
  return (
    <>
      <Stack direction="row" sx={{ position: "absolute", top: compact ? "calc(12px + env(safe-area-inset-top))" : 16, right: "max(16px, env(safe-area-inset-right))", gap: 1 }}>
        <SchemeToggle />
        <Notifications navigate={navigate} />
      </Stack>
      <Stack direction="row" sx={{ position: "absolute", left: { xs: "max(16px, env(safe-area-inset-left))", md: 28 }, bottom: compact ? 14 : 30, alignItems: "flex-end", gap: 1 }}>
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
      return <ClientsPage request={params.get("request")} opened={params.get("client")} />;
    case "profiles":
      return <ProfilesPage navigate={navigate} />;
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

  if (!auth.state?.authenticated) return <SignInPage />;

  const pending = daemon.pairing?.requests.filter((request) => !request.approved).length ?? 0;
  const updateWaiting = daemon.update?.update_available && !daemon.update.dismissed ? 1 : 0;
  const badges: Partial<Record<Page, number>> = { clients: pending, settings: updateWaiting };
  // A tab left open across an upgrade runs the old page against the new server.
  const stale = daemon.server && daemon.server.version !== "test" && __APP_VERSION__ !== daemon.server.version;
  const assets = daemon.web?.assets_version;
  const live = daemon.session?.phase === "streaming";
  document.title = `${titles[route.page]} · Pyroshine`;

  return (
    <>
    <Box
      sx={{
        minHeight: "100dvh",
        bgcolor: "background.default",
        // The height of the navigation at the bottom, which fixed elements keep clear of.
        "--bottom-nav": wide ? "0px" : "calc(60px + env(safe-area-inset-bottom))",
        pb: "var(--bottom-nav)",
      }}
    >
      <Banner live={live} compact={!wide}>
        <Masthead compact={!wide} navigate={navigate} />
      </Banner>
      {!wide && (
        <BottomNavigation page={route.page} navigate={navigate} badges={badges} />
      )}
      <Box sx={{ display: "flex", gap: 4, maxWidth: 1480, mx: "auto", pl: { xs: "max(16px, env(safe-area-inset-left))", md: 4 }, pr: { xs: "max(16px, env(safe-area-inset-right))", md: 4 }, py: { xs: 2, md: 3 } }}>
        {wide && (
          <Box sx={{ width: 220, flexShrink: 0 }}>
            <Box sx={{ position: "sticky", top: 24 }}>
              <Navigation page={route.page} navigate={navigate} badges={badges} />
            </Box>
          </Box>
        )}
        <Box component="main" sx={{ flexGrow: 1, minWidth: 0, maxWidth: 1240 }}>
          {daemon.restarting && (
            <Alert severity="info" icon={<CircularProgress size={18} />} sx={{ mb: 2 }}>
              Pyroshine is restarting. This page will reconnect when it's back.
            </Alert>
          )}
          {!daemon.restarting && daemon.reconnecting && daemon.server && (
            <Alert severity="warning" icon={<CircularProgress size={18} />} sx={{ mb: 2 }}>
              Lost connection to Pyroshine. Reconnecting… Information here may be out of date.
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
                ? `The web interface is version ${assets} but the server is ${daemon.server?.version}. Install matching packages.`
                : `This page is version ${__APP_VERSION__} but the server is now ${daemon.server?.version}. Reload the page.`}
            </Alert>
          )}
          <PageBoundary key={route.page}>
            <Content page={route.page} params={route.params} navigate={navigate} />
          </PageBoundary>
        </Box>
      </Box>
      <Stack sx={{ position: "fixed", bottom: "calc(16px + var(--bottom-nav))", left: 16, right: { xs: 16, md: "auto" }, gap: 1, zIndex: 1400 }}>
        {daemon.notices.map((notice) => (
          <Snackbar key={notice.id} open autoHideDuration={7000} onClose={() => daemon.dismiss(notice.id)} sx={{ position: "static" }}>
            <Alert severity={notice.severity} variant="filled" onClose={() => daemon.dismiss(notice.id)} sx={{ minWidth: { md: 320 }, width: "100%" }}>
              {notice.message}
            </Alert>
          </Snackbar>
        ))}
      </Stack>
    </Box>
    </>
  );
}
