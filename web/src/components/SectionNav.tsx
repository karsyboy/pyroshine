import Box from "@mui/material/Box";
import ButtonBase from "@mui/material/ButtonBase";
import Stack from "@mui/material/Stack";
import Typography from "@mui/material/Typography";
import type { ConfigSchema, SchemaSection } from "../api/types";
import { pageSections, runs } from "../config/sections";
import { insetRing } from "../theme";

/// Windows with room for the side tabs beside the settings: all but phones.
export const SIDE_TABS = "@media (min-width: 540px)";

/// The settings page's side tabs: its sections under their groups. Phones have
/// no room beside the settings, so there the list is a screen of its own,
/// shown while no section is `open`. Sections with unsaved or refused settings
/// are marked; `current` is null while a search is shown instead of a section.
export function SectionNav({
  schema,
  current,
  open,
  onSelect,
  changed,
  issues,
}: {
  schema: ConfigSchema;
  current: string | null;
  open: boolean;
  onSelect: (id: string) => void;
  changed: Set<string>;
  issues: Set<string>;
}) {
  const groups = runs(pageSections(schema), (section) => section.group);
  const marker = (section: SchemaSection) => {
    const paths = schema.fields.filter((field) => field.section === section.id).map((field) => field.path);
    const invalid = paths.some((path) => issues.has(path));
    if (!invalid && !paths.some((path) => changed.has(path))) return null;
    return (
      <Box
        component="span"
        role="img"
        aria-label={invalid ? "has errors" : "changed"}
        sx={{ width: 6, height: 6, flexShrink: 0, bgcolor: invalid ? "error.main" : "primary.main" }}
      />
    );
  };
  return (
    <Stack
      component="nav"
      aria-label="Settings sections"
      sx={{
        display: open ? "none" : "flex",
        width: "100%",
        flexShrink: 0,
        gap: 2,
        [SIDE_TABS]: {
          display: "flex",
          width: { xs: 176, md: 196, lg: 220 },
          // The line the tabs stand on, as under the tabs of the page.
          borderRight: 1,
          borderColor: "divider",
          // Follows the settings, and scrolls by itself on a low screen.
          position: "sticky",
          top: 16,
          maxHeight: "calc(100vh - 32px)",
          overflowY: "auto",
          scrollbarWidth: "thin",
        },
      }}
    >
      {groups.map((group) => (
        <Stack key={group.key} role="group" aria-label={group.key}>
          <Typography variant="overline" color="text.secondary" sx={{ px: 1.5, lineHeight: 2 }}>
            {group.key}
          </Typography>
          {group.items.map((section) => {
            const selected = section.id === current;
            return (
              <ButtonBase
                key={section.id}
                onClick={() => onSelect(section.id)}
                aria-current={selected ? "page" : undefined}
                sx={{
                  gap: 1,
                  justifyContent: "space-between",
                  textAlign: "left",
                  px: 1.5,
                  py: 1.5,
                  transition: "background-color .12s, color .12s",
                  [SIDE_TABS]: {
                    py: 1,
                    color: selected ? "primary.main" : "text.secondary",
                    bgcolor: selected ? "background.raised" : "transparent",
                    borderRight: 3,
                    borderColor: selected ? "primary.main" : "transparent",
                  },
                  "&:hover": { bgcolor: "background.raised", color: "text.primary" },
                  "&.Mui-focusVisible": { boxShadow: (theme) => insetRing(theme.vars!.palette.primary.main) },
                }}
              >
                <Typography variant="body2" sx={{ fontWeight: 500 }}>
                  {section.title}
                </Typography>
                {marker(section)}
              </ButtonBase>
            );
          })}
        </Stack>
      ))}
    </Stack>
  );
}
