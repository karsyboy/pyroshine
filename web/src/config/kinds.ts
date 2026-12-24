import type { FieldKind } from "../api/types";

/// Field kinds the settings editor has a control for (see FieldControl).
export const renderedKinds: FieldKind["type"][] = [
  "text",
  "path",
  "bool",
  "integer",
  "number",
  "port",
  "choice",
  "integer_choice",
  "command",
  "command_list",
  "prep_command_list",
  "named_command_list",
  "shared_folder_list",
  "path_list",
  "text_list",
  "environment",
  "applications",
  "scanners",
];
