import { useState } from "react";
import Box from "@mui/material/Box";
import ButtonBase from "@mui/material/ButtonBase";
import Tooltip from "@mui/material/Tooltip";
import Check from "@mui/icons-material/Check";
import { iconUrl } from "../api/client";
import type { Profile } from "../api/types";
import { COLORS, textOn } from "../state/profiles";
import { DISPLAY_FONT, PIXEL_CORNERS } from "../theme";

/// What a badge shows of a profile.
export type Face = Pick<Profile, "name" | "color" | "icon">;

/// A profile's icon, or without one its color with the first letter of its name.
export function ProfileBadge({ profile, size = 40 }: { profile: Face; size?: number }) {
  const { color, icon } = profile;
  const url = icon === undefined ? null : iconUrl(icon, color);
  // An icon that the server does not know, or has no more, is the letter.
  const [missing, setMissing] = useState<string | null>(null);
  if (url !== null && url !== missing) {
    return (
      <Box
        component="img"
        src={url}
        alt=""
        aria-hidden="true"
        draggable={false}
        onError={() => setMissing(url)}
        sx={{ width: size, height: size, flexShrink: 0, clipPath: PIXEL_CORNERS }}
      />
    );
  }
  return (
    <Box
      component="span"
      aria-hidden="true"
      sx={{
        width: size,
        height: size,
        flexShrink: 0,
        display: "inline-flex",
        alignItems: "center",
        justifyContent: "center",
        clipPath: PIXEL_CORNERS,
        fontFamily: DISPLAY_FONT,
        fontSize: size * 0.55,
        lineHeight: 1,
        textTransform: "uppercase",
        bgcolor: color ?? "background.raised",
        color: color ? textOn(color) : "text.primary",
      }}
    >
      {[...profile.name.trim()][0] ?? "?"}
    </Box>
  );
}

/// The colors to choose from; one that was set elsewhere is offered too.
export function ColorPicker({ value, onChange, disabled }: { value: string | null; onChange: (color: string | null) => void; disabled?: boolean }) {
  const own = value && !COLORS.some((color) => color.value === value) ? [{ value, name: "Its color now" }] : [];
  const options: { value: string | null; name: string }[] = [...COLORS, ...own, { value: null, name: "No color" }];
  return (
    <Box role="group" aria-label="Color" sx={{ display: "flex", flexWrap: "wrap", gap: 1 }}>
      {options.map((option) => {
        const selected = option.value === value;
        return (
          <Tooltip key={option.name} title={option.name}>
            <ButtonBase
              aria-label={option.name}
              aria-pressed={selected}
              disabled={disabled}
              onClick={() => onChange(option.value)}
              sx={{
                width: 40,
                height: 40,
                borderRadius: "3px",
                bgcolor: option.value ?? "background.raised",
                border: option.value ? 0 : 1,
                borderColor: "background.edge",
                color: option.value ? textOn(option.value) : "text.primary",
                outline: selected ? "2px solid" : "none",
                outlineColor: "text.primary",
                outlineOffset: 2,
                "&.Mui-focusVisible": { outline: "2px solid", outlineColor: "primary.main", outlineOffset: 2 },
              }}
            >
              {selected && <Check fontSize="small" />}
            </ButtonBase>
          </Tooltip>
        );
      })}
    </Box>
  );
}
