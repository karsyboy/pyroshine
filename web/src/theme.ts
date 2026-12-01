import { createTheme, type Theme } from "@mui/material/styles";
// Pixelify Sans, from upstream Moonshine, under the SIL Open Font License (public/fonts/OFL.txt,
// shipped beside the built page).
import pixelify from "./assets/fonts/pixelify-sans.woff2";

// Pyroshine's look follows upstream Moonshine's control panel: a night palette, the Pixelify Sans
// display face for the wordmark and page titles, stepped pixel corners on buttons and thin
// bordered panels. Pyroshine's accent is an ember orange where Moonshine's is gold.

declare module "@mui/material/styles" {
  interface TypeBackground {
    /** A raised face inside a panel: button faces, the open page in the rail. */
    raised: string;
    /** The pixel edge around a button face. */
    edge: string;
  }
  interface Palette {
    chart: ChartPalette;
  }
  interface PaletteOptions {
    chart?: ChartPalette;
  }
}

/** Colors of Home's live graphs. Pipeline stages run bottom to top of the latency stack, and
 *  neighbours alternate warm and cool so adjacent bands stay apart; queue waits are muted. */
export interface ChartPalette {
  /** The main series of a graph (potion cyan, as on Moonshine). */
  data: string;
  /** A second series beside it. */
  second: string;
  grid: string;
  capture_queue: string;
  import: string;
  convert: string;
  submit: string;
  encode: string;
  output_queue: string;
  packetize: string;
  send_queue: string;
  send: string;
}

/** Pixel-stepped corners, as Moonshine's buttons have. */
export const PIXEL_CORNERS =
  "polygon(0 4px, 2px 4px, 2px 2px, 4px 2px, 4px 0, calc(100% - 4px) 0, calc(100% - 4px) 2px, calc(100% - 2px) 2px, " +
  "calc(100% - 2px) 4px, 100% 4px, 100% calc(100% - 4px), calc(100% - 2px) calc(100% - 4px), calc(100% - 2px) calc(100% - 2px), " +
  "calc(100% - 4px) calc(100% - 2px), calc(100% - 4px) 100%, 4px 100%, 4px calc(100% - 2px), 2px calc(100% - 2px), 2px calc(100% - 4px), 0 calc(100% - 4px))";

/** Smaller steps, for pills and counts. */
export const PIXEL_CORNERS_SMALL =
  "polygon(2px 0, calc(100% - 2px) 0, calc(100% - 2px) 2px, 100% 2px, 100% calc(100% - 2px), calc(100% - 2px) calc(100% - 2px), " +
  "calc(100% - 2px) 100%, 2px 100%, 2px calc(100% - 2px), 0 calc(100% - 2px), 0 2px, 2px 2px)";

/** A focus ring drawn inside the element, since the stepped corners clip anything outside it. */
export const insetRing = (color: string, width = 2) => `inset 0 0 0 ${width}px ${color}`;

export const DISPLAY_FONT = '"Pixelify Sans", ui-monospace, monospace';
const BODY_FONT = 'system-ui, -apple-system, "Segoe UI", "Noto Sans", "Helvetica Neue", Arial, sans-serif';
export const MONO_FONT = 'ui-monospace, "SFMono-Regular", "DejaVu Sans Mono", Menlo, monospace';

/** Night colors that stay the same in both schemes (the banner, the stream). */
export const NIGHT = {
  sky: "#0e0a1f",
  ember: "#ff8a3d",
  flame: "#ffc857",
};

/** The theme's CSS variables (always set: the theme uses `cssVariables`). */
const v = (theme: Theme) => theme.vars!;

export const theme = createTheme({
  cssVariables: { colorSchemeSelector: "data" },
  colorSchemes: {
    light: {
      palette: {
        primary: { main: "#c2410c", contrastText: "#ffffff" },
        secondary: { main: "#6d4fc2", contrastText: "#ffffff" },
        success: { main: "#1d7f4c" },
        warning: { main: "#9a5f06" },
        error: { main: "#b8323f" },
        info: { main: "#2f5fc4" },
        background: { default: "#f5f2fb", paper: "#ffffff", raised: "#ebe8f7", edge: "#aaa0d6" },
        text: { primary: "#1c1638", secondary: "#5d5786" },
        divider: "#dcd5ef",
        action: { hover: "rgba(109, 79, 194, 0.08)", selected: "rgba(109, 79, 194, 0.14)" },
        chart: {
          data: "#13808a",
          second: "#6d4fc2",
          grid: "#ebe6f6",
          capture_queue: "#b3aecb",
          import: "#3f6fd6",
          convert: "#e0782a",
          submit: "#8a6fd8",
          encode: "#1b9aa6",
          output_queue: "#c9b48a",
          packetize: "#c4479c",
          send_queue: "#9ba6bb",
          send: "#6aa62a",
        },
      },
    },
    dark: {
      palette: {
        primary: { main: "#ff8a3d", contrastText: "#1d0e04" },
        secondary: { main: "#a99cf0", contrastText: "#14102b" },
        success: { main: "#6fdc9a" },
        warning: { main: "#f0b45a" },
        error: { main: "#f2808a" },
        info: { main: "#8db4ff" },
        background: { default: "#0e0a1f", paper: "#171233", raised: "#211a4c", edge: "#5a4fa8" },
        text: { primary: "#eeeaff", secondary: "#a59fcb" },
        divider: "#2e2759",
        action: { hover: "rgba(169, 156, 240, 0.08)", selected: "rgba(169, 156, 240, 0.16)" },
        chart: {
          data: "#5adce6",
          second: "#a99cf0",
          grid: "#241d52",
          capture_queue: "#6b6499",
          import: "#6b93ff",
          convert: "#f08c3c",
          submit: "#a48cf0",
          encode: "#5adce6",
          output_queue: "#8f7d5a",
          packetize: "#e46cc4",
          send_queue: "#5d6b86",
          send: "#9ad66a",
        },
      },
    },
  },
  shape: { borderRadius: 3 },
  typography: {
    fontFamily: BODY_FONT,
    h4: {
      fontFamily: DISPLAY_FONT,
      fontWeight: 500,
      fontSize: "2.1rem",
      lineHeight: 1.1,
      letterSpacing: 0.5,
      textTransform: "lowercase",
    },
    h5: { fontWeight: 600, letterSpacing: 0 },
    h6: { fontWeight: 600, fontSize: "1.05rem", letterSpacing: 0 },
    subtitle1: { fontWeight: 600 },
    button: { textTransform: "none", fontWeight: 500, letterSpacing: 0.1 },
    overline: { letterSpacing: "0.07em", fontWeight: 600, fontSize: "0.75rem", lineHeight: 1.6 },
  },
  components: {
    MuiCssBaseline: {
      styleOverrides: `
        @font-face {
          font-family: "Pixelify Sans";
          src: url(${pixelify}) format("woff2");
          font-weight: 400 700;
          font-display: swap;
        }
      `,
    },
    // No ripples: a press shows as the face sinking (the shade moves from the bottom to the top).
    MuiButtonBase: { defaultProps: { disableRipple: true } },
    MuiButton: {
      defaultProps: { disableElevation: true },
      styleOverrides: {
        root: ({ theme }) => ({
          borderRadius: 0,
          clipPath: PIXEL_CORNERS,
          paddingInline: 14,
          transition: "background-color .12s, filter .12s",
          "&.Mui-disabled": { opacity: 0.5 },
          "&.Mui-focusVisible": { boxShadow: insetRing(v(theme).palette.primary.main) },
        }),
        sizeSmall: { paddingInline: 10 },
        contained: ({ theme }) => ({
          boxShadow: "inset 0 -2px 0 rgba(0, 0, 0, 0.28)",
          "&:hover": { boxShadow: "inset 0 -2px 0 rgba(0, 0, 0, 0.28)", filter: "brightness(1.08)" },
          "&:active": { boxShadow: "inset 0 2px 0 rgba(0, 0, 0, 0.28)" },
          "&.Mui-focusVisible": { boxShadow: `${insetRing(v(theme).palette.background.default)}, inset 0 -2px 0 rgba(0, 0, 0, 0.28)` },
          "&.Mui-disabled": { color: v(theme).palette.text.secondary, backgroundColor: v(theme).palette.background.raised },
        }),
        // Moonshine's plain button: a raised face inside a one-pixel stepped edge.
        outlined: ({ theme, ownerState }) => {
          const palette = v(theme).palette;
          // Plain buttons read in the text color; a colored one (error, warning) keeps its color.
          const plain = !ownerState.color || ownerState.color === "primary" || ownerState.color === "inherit";
          return {
            ...(plain && { color: palette.text.primary }),
            position: "relative",
            isolation: "isolate",
            border: 0,
            backgroundColor: palette.background.edge,
            "&::before": {
              content: '""',
              position: "absolute",
              inset: 1,
              zIndex: -1,
              clipPath: PIXEL_CORNERS,
              backgroundColor: palette.background.raised,
              boxShadow: `inset 0 -2px 0 ${palette.divider}`,
              transition: "background-color .12s",
            },
            "&:hover": { border: 0, backgroundColor: palette.background.edge },
            "&:hover::before": { backgroundColor: palette.divider },
            "&:active::before": { boxShadow: `inset 0 2px 0 ${palette.divider}` },
            "&.Mui-focusVisible": { boxShadow: "none", backgroundColor: palette.primary.main },
            "&.Mui-focusVisible::before": { inset: 2 },
            "&.Mui-disabled": { border: 0 },
          };
        },
        // Text buttons are quiet: the text color, the accent only on hover. Error and other colors stay.
        text: ({ theme, ownerState }) => {
          const palette = v(theme).palette;
          const plain = !ownerState.color || ownerState.color === "primary";
          return {
            ...(plain && { color: palette.text.secondary }),
            "&:hover": { backgroundColor: palette.action.hover, ...(plain && { color: palette.text.primary }) },
          };
        },
      },
    },
    MuiIconButton: {
      styleOverrides: {
        root: ({ theme }) => ({
          borderRadius: 0,
          clipPath: PIXEL_CORNERS,
          "&:hover": { backgroundColor: v(theme).palette.action.hover },
          "&.Mui-focusVisible": { boxShadow: insetRing(v(theme).palette.primary.main) },
        }),
      },
    },
    // A segmented control: one raised strip, the chosen segment lifted out of it.
    MuiToggleButtonGroup: {
      styleOverrides: {
        root: ({ theme }) => ({
          gap: 2,
          padding: 2,
          clipPath: PIXEL_CORNERS,
          backgroundColor: v(theme).palette.background.raised,
        }),
        grouped: { border: 0, borderRadius: 0, margin: 0, "&:not(:first-of-type)": { borderLeft: 0, marginLeft: 0 } },
      },
    },
    MuiToggleButton: {
      styleOverrides: {
        root: ({ theme }) => {
          const palette = v(theme).palette;
          return {
            border: 0,
            borderRadius: 0,
            clipPath: PIXEL_CORNERS,
            paddingInline: 12,
            textTransform: "none",
            fontWeight: 500,
            color: palette.text.secondary,
            "&:hover": { backgroundColor: palette.action.hover, color: palette.text.primary },
            "&.Mui-selected, &.Mui-selected:hover": {
              color: palette.text.primary,
              backgroundColor: palette.background.paper,
              boxShadow: `inset 0 -2px 0 ${palette.primary.main}`,
            },
            "&.Mui-focusVisible": { boxShadow: insetRing(palette.primary.main) },
          };
        },
      },
    },
    // A pressable card (Play's posters): an inset ring on focus and a lift on hover, without
    // MUI's grey overlay box.
    MuiCardActionArea: {
      styleOverrides: {
        root: ({ theme }) => ({
          "&:hover": { backgroundColor: v(theme).palette.action.hover },
          // An outline paints above the box art; an inset shadow would sit under it.
          "&.Mui-focusVisible": { outline: `2px solid ${v(theme).palette.primary.main}`, outlineOffset: -2 },
          "&.Mui-disabled": { opacity: 0.6 },
        }),
        focusHighlight: { display: "none" },
      },
    },
    MuiPaper: { styleOverrides: { root: { backgroundImage: "none" } } },
    MuiCard: {
      defaultProps: { variant: "outlined" },
      styleOverrides: { root: { borderRadius: 3 } },
    },
    MuiCardContent: { styleOverrides: { root: { padding: 20, "&:last-child": { paddingBottom: 20 } } } },
    // Moonshine's pills: a soft fill in the chip's color, no outline, small stepped corners.
    MuiChip: {
      styleOverrides: {
        root: ({ theme, ownerState }) => {
          const palette = v(theme).palette;
          const tone = ownerState.color && ownerState.color !== "default" ? palette[ownerState.color].main : null;
          return {
            borderRadius: 0,
            clipPath: PIXEL_CORNERS_SMALL,
            border: 0,
            fontWeight: 500,
            color: tone ?? palette.text.secondary,
            backgroundColor: tone ? `color-mix(in srgb, ${tone} 16%, transparent)` : palette.background.raised,
          };
        },
        label: { paddingInline: 9 },
      },
    },
    MuiTextField: { defaultProps: { size: "small", fullWidth: true } },
    MuiSelect: { defaultProps: { size: "small" } },
    MuiOutlinedInput: {
      styleOverrides: {
        root: ({ theme }) => ({ backgroundColor: theme.vars?.palette.action.hover }),
      },
    },
    MuiTooltip: { defaultProps: { arrow: true, enterDelay: 400 } },
    MuiDialog: { styleOverrides: { paper: { borderRadius: 4 } } },
    // Alerts: a soft tint of their color, like the chips, and the icon in the full color.
    MuiAlert: {
      styleOverrides: {
        root: { borderRadius: 3 },
        standard: ({ theme, ownerState }) => {
          const palette = v(theme).palette;
          const tone = palette[ownerState.severity ?? "info"].main;
          return {
            color: palette.text.primary,
            backgroundColor: `color-mix(in srgb, ${tone} 12%, ${palette.background.paper})`,
            "& .MuiAlert-icon": { color: tone },
          };
        },
        outlined: ({ theme, ownerState }) => {
          const palette = v(theme).palette;
          const tone = palette[ownerState.severity ?? "info"].main;
          return { color: palette.text.primary, borderColor: `color-mix(in srgb, ${tone} 55%, transparent)`, "& .MuiAlert-icon": { color: tone } };
        },
      },
    },
    MuiTabs: { styleOverrides: { indicator: { height: 3 } } },
    MuiTab: { styleOverrides: { root: { textTransform: "none", fontWeight: 600, minHeight: 44 } } },
    MuiLinearProgress: { styleOverrides: { root: { borderRadius: 0 } } },
  },
});
