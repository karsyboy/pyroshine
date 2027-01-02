import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import Alert from "@mui/material/Alert";
import AlertTitle from "@mui/material/AlertTitle";
import Box from "@mui/material/Box";
import Button from "@mui/material/Button";
import Card from "@mui/material/Card";
import CircularProgress from "@mui/material/CircularProgress";
import Divider from "@mui/material/Divider";
import FormControlLabel from "@mui/material/FormControlLabel";
import IconButton from "@mui/material/IconButton";
import InputAdornment from "@mui/material/InputAdornment";
import Link from "@mui/material/Link";
import Paper from "@mui/material/Paper";
import Stack from "@mui/material/Stack";
import Switch from "@mui/material/Switch";
import TextField from "@mui/material/TextField";
import Typography from "@mui/material/Typography";
import ArrowBack from "@mui/icons-material/ArrowBack";
import Close from "@mui/icons-material/Close";
import RestartAlt from "@mui/icons-material/RestartAlt";
import Search from "@mui/icons-material/Search";
import { api, errorKind, errorMessage } from "../api/client";
import type { ConfigDocument, ConfigIssue, ConfigSchema, ConfigValues, FieldSpec } from "../api/types";
import { ConfirmDialog, PageHeader } from "../components/common";
import { DesktopDevicesCard } from "../components/DesktopDevices";
import { RestartButton } from "../components/Restart";
import { FieldControl, FieldRow } from "../components/fields";
import { SIDE_TABS, SectionNav } from "../components/SectionNav";
import { TrueHdrCard } from "../components/TrueHdr";
import { changedFields, draftAfterReload, equal, getPath, issueField, normalize, setPath } from "../config/draft";
import { ELSEWHERE, applies, conditionText, findSection, matches, pageSections, runs, searchSettings, valueText } from "../config/sections";
import { useDaemon } from "../state/daemon";
import { setPreference, usePreferences } from "../state/preferences";
import { TRUE_HDR } from "../state/trueHdr";
import { DesktopModeControls } from "./DesktopMode";

function RestartNotice({ saved }: { saved: boolean }) {
  return (
    <Alert severity="info" icon={<RestartAlt />} sx={{ mb: 3 }}>
      <AlertTitle>{saved ? "Settings saved. Restart Pyroshine to apply them." : "Restart Pyroshine to apply your saved settings."}</AlertTitle>
      Restarting ends any active stream.
      <Box sx={{ mt: 1.5 }}>
        <RestartButton variant="contained" label="Restart now" />
      </Box>
    </Alert>
  );
}

const INFO_FINDINGS = {
  label: "Informational findings",
  help: "Show minor notes on Home, like a game running below the stream's frame rate. Warnings always show.",
};

/// Preferences of this browser shown beside the server's logging settings.
/// They apply at once and are not part of the configuration file.
function BrowserPreferences() {
  const { infoFindings } = usePreferences();
  return (
    <Box>
      <Typography variant="subtitle1" component="h3" sx={{ fontWeight: 600 }}>
        This browser
      </Typography>
      <Typography variant="body2" color="text.secondary" sx={{ mb: 1.5 }}>
        Saved in this browser. Applies right away.
      </Typography>
      <Card sx={{ px: 3 }}>
        <Stack direction={{ xs: "column", md: "row" }} sx={{ gap: { xs: 1, md: 3 }, py: 2, alignItems: { md: "center" } }}>
          <Box sx={{ flex: 1, minWidth: 0 }}>
            <Typography variant="subtitle2">{INFO_FINDINGS.label}</Typography>
            <Typography variant="body2" color="text.secondary" sx={{ mt: 0.25 }}>
              {INFO_FINDINGS.help}
            </Typography>
          </Box>
          <Switch
            checked={infoFindings}
            onChange={(event) => setPreference("infoFindings", event.target.checked)}
            slotProps={{ input: { "aria-label": INFO_FINDINGS.label } }}
          />
        </Stack>
      </Card>
    </Box>
  );
}

export function SettingsPage({ section, navigate }: { section: string | null; navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const [document, setDocument] = useState<ConfigDocument | null>(null);
  const [schema, setSchema] = useState<ConfigSchema | null>(null);
  const [draft, setDraft] = useState<ConfigValues | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const { showAdvanced } = usePreferences();
  const [query, setQuery] = useState("");
  const [issues, setIssues] = useState<ConfigIssue[]>([]);
  const [saving, setSaving] = useState(false);
  const [justSaved, setJustSaved] = useState(false);
  const [conflict, setConflict] = useState(false);
  /// The file is newer than the edited version; read it again once no edits are left.
  const [outdated, setOutdated] = useState(false);
  const [discard, setDiscard] = useState(false);
  const open = useRef<{ document: ConfigDocument; draft: ConfigValues } | null>(null);
  open.current = document && draft ? { document, draft } : null;
  const requests = useRef(0);

  // Runs on every reconnect too (a phone that wakes up), so it must not lose unsaved edits.
  const load = useCallback(async () => {
    const request = ++requests.current;
    setLoadError(null);
    try {
      const loaded = await api.loadConfig();
      if (request !== requests.current) return;
      const next = draftAfterReload(loaded.schema.fields, open.current, loaded.document);
      setConflict(next === null);
      setOutdated(next === null);
      if (next === null) return;
      setDocument(loaded.document);
      setSchema(loaded.schema);
      setDraft(next);
      if (next === loaded.document.values) setIssues([]);
    } catch (error) {
      if (request === requests.current) setLoadError(errorMessage(error));
    }
  }, []);

  useEffect(() => {
    if (daemon.connected) void load();
  }, [daemon.connected, load]);

  const changed = useMemo(
    () => new Set(schema && document && draft ? changedFields(schema.fields, document.values, draft) : []),
    [schema, document, draft],
  );

  // After a restart the running configuration is the saved one.
  const startedAt = daemon.server?.started_at_ms;
  const seenStart = useRef(startedAt);
  useEffect(() => {
    if (startedAt === undefined || startedAt === seenStart.current) return;
    const restarted = seenStart.current !== undefined;
    seenStart.current = startedAt;
    if (restarted && changed.size === 0) {
      setJustSaved(false);
      void load();
    }
  }, [startedAt, changed.size, load]);

  // Another window saved the file while this page is open. Each save counts once: the file can
  // have changed again since, without the server knowing.
  const seenSave = useRef(daemon.configSaved);
  useEffect(() => {
    if (saving || !daemon.configSaved || daemon.configSaved === seenSave.current) return;
    seenSave.current = daemon.configSaved;
    if (daemon.configSaved.revision !== open.current?.document.revision) void load();
  }, [daemon.configSaved, saving, load]);

  useEffect(() => {
    if (outdated && changed.size === 0) void load();
  }, [outdated, changed.size, load]);

  if (loadError) {
    return (
      <>
        <PageHeader title="Settings" />
        <Alert severity="error" action={<Button onClick={() => void load()}>Retry</Button>}>
          {loadError}
        </Alert>
      </>
    );
  }
  if (!document || !schema || !draft) {
    return (
      <>
        <PageHeader title="Settings" />
        <CircularProgress />
      </>
    );
  }

  const readOnly = !document.writable;
  const issueFields = new Set(issues.map((issue) => issueField(issue.path)).filter((path): path is string => path !== null));
  const sections = pageSections(schema);
  const current = findSection(sections, section);
  const openSection = (id: string) => {
    setQuery("");
    navigate(`settings?section=${id}`);
  };
  const currentFields = schema.fields.filter((field) => field.section === current.id);
  // A changed or refused setting stays in view whatever else hides it.
  const pinned = (field: FieldSpec) => changed.has(field.path) || issueFields.has(field.path);
  const fields = currentFields.filter((field) => pinned(field) || ((showAdvanced || !field.advanced) && applies(field, draft)));
  const hiddenAdvanced = currentFields.filter((field) => field.advanced && applies(field, draft) && !fields.includes(field)).length;
  const results = query.trim() ? searchSettings(schema, query.trim()) : null;
  const browserPreferenceFound = results !== null && matches(query.trim(), `${INFO_FINDINGS.label} ${INFO_FINDINGS.help}`);
  const trueHdrFound = results !== null && matches(query.trim(), `${TRUE_HDR.label} ${TRUE_HDR.help}`);
  const fieldError = (field: FieldSpec) =>
    issues
      .filter((issue) => issueField(issue.path) === field.path)
      .map((issue) => (issue.path === field.path ? issue.message : `${issue.path}: ${issue.message}`))
      .join("; ") || undefined;
  const update = (path: string, value: unknown) => {
    setDraft((values) => (values ? setPath(values, path, value) : values));
    setJustSaved(false);
  };

  const rows = (shown: FieldSpec[], searching = false) => (
    <Card sx={{ px: { xs: 2, md: 3 } }}>
      {shown.map((field, index) => {
        const value = getPath(draft, field.path) ?? null;
        const initial = getPath(document.defaults, field.path) ?? null;
        return (
          <Box key={field.path}>
            {index > 0 && <Divider />}
            <FieldRow
              spec={field}
              changed={changed.has(field.path)}
              note={searching && !applies(field, draft) ? conditionText(field, schema) : null}
              reset={
                equal(value, initial)
                  ? undefined
                  : { defaultText: valueText(field, initial), onReset: () => update(field.path, initial), disabled: readOnly || saving }
              }
            >
              <FieldControl spec={field} value={value} onChange={(next) => update(field.path, next)} error={fieldError(field)} disabled={readOnly || saving} />
            </FieldRow>
          </Box>
        );
      })}
    </Card>
  );
  const parts = runs(fields, (field) => field.heading);

  const save = async () => {
    setSaving(true);
    setIssues([]);
    try {
      const values = normalize(draft, schema.fields);
      const report = await api.validateConfig(values);
      if (!report.valid) {
        setIssues(report.issues);
        const first = report.issues.map((issue) => issueField(issue.path)).find(Boolean);
        const target = schema.fields.find((field) => field.path === first);
        if (target && !ELSEWHERE.has(target.section)) openSection(target.section);
        return;
      }
      const outcome = await api.saveConfig(values, document.revision);
      // Saved, so no longer an edit that the reload would keep.
      setDocument({ ...document, revision: outcome.revision, values });
      setDraft(values);
      await load();
      setJustSaved(outcome.restart_required);
      daemon.notify("success", outcome.restart_required ? "Settings saved. Restart Pyroshine to apply them." : "Settings saved.");
    } catch (error) {
      if (errorKind(error) === "conflict") {
        setConflict(true);
        setOutdated(true);
      } else if (errorKind(error) === "invalid") setIssues([{ path: null, message: errorMessage(error) }]);
      else daemon.notify("error", errorMessage(error));
    } finally {
      setSaving(false);
    }
  };

  const generalIssues = issues.filter(
    (issue) =>
      !issueField(issue.path) ||
      !schema.fields.some((field) => field.path === issueField(issue.path) && !ELSEWHERE.has(field.section)),
  );

  return (
    <Box sx={{ pb: changed.size > 0 ? 10 : 0 }}>
      <PageHeader
        title="Settings"
        subtitle={<Box component="span" sx={{ fontFamily: "monospace" }}>{document.path}</Box>}
        actions={
          <FormControlLabel
            control={<Switch checked={showAdvanced} onChange={(event) => setPreference("showAdvanced", event.target.checked)} />}
            label="Show advanced"
          />
        }
      />
      {readOnly && (
        <Alert severity="warning" sx={{ mb: 3 }}>
          <AlertTitle>Read-only configuration</AlertTitle>
          {document.read_only_reason}
        </Alert>
      )}
      {(justSaved || (document.restart_required && changed.size === 0)) && <RestartNotice saved={justSaved} />}
      {generalIssues.length > 0 && (
        <Alert severity="error" sx={{ mb: 3 }}>
          <AlertTitle>Settings weren't saved</AlertTitle>
          {generalIssues.map((issue, index) => (
            <div key={index}>{issue.path ? `${issue.path}: ${issue.message}` : issue.message}</div>
          ))}
        </Alert>
      )}

      <TextField
        value={query}
        onChange={(event) => setQuery(event.target.value)}
        onKeyDown={(event) => event.key === "Escape" && setQuery("")}
        placeholder="Search settings"
        fullWidth
        sx={{ mb: 3, maxWidth: 560 }}
        slotProps={{
          htmlInput: { "aria-label": "Search settings", spellCheck: false },
          input: {
            startAdornment: (
              <InputAdornment position="start">
                <Search fontSize="small" />
              </InputAdornment>
            ),
            endAdornment: query && (
              <InputAdornment position="end">
                <IconButton size="small" aria-label="Clear search" onClick={() => setQuery("")}>
                  <Close fontSize="small" />
                </IconButton>
              </InputAdornment>
            ),
          },
        }}
      />

      <Stack sx={{ gap: { xs: 2, lg: 3 }, [SIDE_TABS]: { flexDirection: "row", alignItems: "flex-start" } }}>
        <SectionNav schema={schema} current={results ? null : current.id} open={results !== null || section !== null} onSelect={openSection} changed={changed} issues={issueFields} />
        {results ? (
          <Stack sx={{ flex: 1, minWidth: 0, width: "100%", gap: 3 }}>
            {results.map(({ section: found, fields: hits }) => (
              <Box key={found.id}>
                <Link component="button" type="button" variant="subtitle1" onClick={() => openSection(found.id)} sx={{ mb: 1, fontWeight: 600 }}>
                  {found.group} → {found.title}
                </Link>
                {rows(hits, true)}
              </Box>
            ))}
            {trueHdrFound && <TrueHdrCard />}
            {browserPreferenceFound && <BrowserPreferences />}
            {results.length === 0 && !trueHdrFound && !browserPreferenceFound && (
              <Typography color="text.secondary" role="status">
                No setting matches “{query.trim()}”. Applications and game launchers are on the{" "}
                <Link component="button" type="button" variant="body1" onClick={() => navigate("library")} sx={{ verticalAlign: "baseline" }}>
                  Applications
                </Link>{" "}
                page; release checks and the password are under Updates and Maintenance above.
              </Typography>
            )}
          </Stack>
        ) : (
          // A phone shows the list of sections until one is chosen.
          <Box sx={{ flex: 1, minWidth: 0, width: "100%", display: section === null ? "none" : "block", [SIDE_TABS]: { display: "block" } }}>
            <Button size="small" startIcon={<ArrowBack />} onClick={() => navigate("settings")} sx={{ mb: 1, [SIDE_TABS]: { display: "none" } }}>
              All sections
            </Button>
            <Typography variant="h5">{current.title}</Typography>
            <Typography variant="body2" color="text.secondary" sx={{ mb: 2 }}>
              {current.description}
            </Typography>
            <Stack sx={{ gap: 3 }}>
              {parts.map((part) => (
                <Box key={part.key ?? ""}>
                  {parts.length > 1 && part.key && (
                    <Typography variant="subtitle1" component="h3" sx={{ mb: 1, fontWeight: 600 }}>
                      {part.key}
                    </Typography>
                  )}
                  {rows(part.items)}
                  {current.id === "video" && part.key === "Picture" && (
                    <Box sx={{ mt: 2 }}>
                      <TrueHdrCard />
                    </Box>
                  )}
                </Box>
              ))}
            </Stack>
            {hiddenAdvanced > 0 && (
              <Button size="small" sx={{ mt: 1.5 }} onClick={() => setPreference("showAdvanced", true)}>
                Show {hiddenAdvanced} advanced {hiddenAdvanced === 1 ? "setting" : "settings"}
              </Button>
            )}
            {current.id === "desktop" && (
              <Box sx={{ mt: 3 }}>
                <DesktopModeControls />
                <DesktopDevicesCard />
              </Box>
            )}
            {current.id === "history" && (
              <Box sx={{ mt: 3 }}>
                <BrowserPreferences />
              </Box>
            )}
          </Box>
        )}
      </Stack>

      {changed.size > 0 && (
        <Paper
          elevation={6}
          sx={{
            position: "fixed",
            bottom: "calc(24px + var(--bottom-nav, 0px))",
            left: "50%",
            transform: { xs: "translateX(-50%)", md: "translateX(calc(-50% + 126px))" },
            maxWidth: "calc(100vw - 32px)",
            px: 2.5,
            py: 1.25,
            border: 1,
            borderColor: "divider",
            display: "flex",
            alignItems: "center",
            gap: 2,
            zIndex: 1200,
          }}
        >
          <Typography variant="body2">
            {changed.size} unsaved {changed.size === 1 ? "change" : "changes"}
          </Typography>
          <Button color="inherit" onClick={() => setDiscard(true)} disabled={saving}>
            Discard
          </Button>
          <Button variant="contained" onClick={() => void save()} disabled={saving || readOnly}>
            {saving ? "Saving…" : "Save"}
          </Button>
        </Paper>
      )}

      <ConfirmDialog
        open={discard}
        title="Discard changes?"
        confirm="Discard"
        destructive
        onConfirm={() => {
          setDraft(document.values);
          setIssues([]);
          setDiscard(false);
        }}
        onClose={() => setDiscard(false)}
      >
        Your unsaved changes will be lost.
      </ConfirmDialog>
      <ConfirmDialog
        open={conflict}
        title="The configuration changed"
        confirm="Reload"
        onConfirm={() => {
          setConflict(false);
          setDraft(document.values);
          setIssues([]);
        }}
        onClose={() => setConflict(false)}
      >
        The configuration file was changed somewhere else. Reload and make your changes again. Nothing was
        overwritten.
      </ConfirmDialog>
    </Box>
  );
}
