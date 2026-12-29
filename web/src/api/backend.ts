// The management API as the UI uses it; `http.ts` implements it against the
// Pyroshine server (`/api/v1/`).

import type {
  ClientPermissions,
  ClientSettings,
  RestorePlan,
  Restored,
  SettingsBackup,
  DesktopStatus,
  AuthState,
  ClientsSnapshot,
  ConfigDocument,
  ConfigSchema,
  ConfigValues,
  BuiltinIcon,
  Console,
  ConsoleSettings,
  ConsolesSnapshot,
  HealthReport,
  HistoryEntry,
  HistoryPage,
  LibrarySnapshot,
  NewConsole,
  NewConsoleCopy,
  PlayTimesSnapshot,
  SharedGamesSnapshot,
  StreamToken,
  Overview,
  PairingLink,
  PairingResolution,
  PairingSnapshot,
  SaveOutcome,
  ServerEvent,
  SessionSnapshot,
  StreamStats,
  UiError,
  UpdateStatus,
  ValidationReport,
  WebSession,
} from "./types";

/** Events of the live stream (`GET /api/v1/stream`), by name. */
export interface StreamEvents {
  overview: Overview;
  session: SessionSnapshot;
  pairing: PairingSnapshot;
  "pairing-requested": unknown;
  "pairing-resolved": PairingResolution;
  clients: ClientsSnapshot;
  consoles: ConsolesSnapshot;
  "config-saved": { revision: string; restart_required: boolean };
  stats: StreamStats;
  "server-event": ServerEvent;
  health: HealthReport;
  library: LibrarySnapshot;
  history: HistoryEntry;
  update: UpdateStatus;
}

export type StreamEventName = keyof StreamEvents;

export interface StreamHandlers {
  /** A named event arrived. A stream always starts with `overview`. */
  event: <K extends StreamEventName>(name: K, payload: StreamEvents[K]) => void;
  /** The stream is lost and being re-established (server restart, network). */
  disconnected: () => void;
  /** The session ended; sign in again. */
  signedOut: () => void;
}

export interface Backend {
  auth(): Promise<AuthState>;
  setup(code: string, password: string): Promise<AuthState>;
  login(password: string): Promise<AuthState>;
  logout(): Promise<void>;
  changePassword(current: string, next: string): Promise<void>;
  webSessions(): Promise<WebSession[]>;
  revokeWebSession(id: string): Promise<void>;

  overview(): Promise<Overview>;
  endSession(): Promise<void>;
  desktopStatus(): Promise<DesktopStatus>;
  authorizeDesktop(): Promise<void>;
  restoreDesktop(): Promise<DesktopStatus>;
  /// Shut down normally and start again; ends a running session.
  restart(): Promise<void>;
  approvePairing(clientId: string, request: string, pin: string, label: string): Promise<void>;
  rejectPairing(clientId: string, request: string): Promise<void>;
  createPairingLink(): Promise<PairingLink>;
  withdrawPairingLink(): Promise<void>;
  renameClient(fingerprint: string, label: string): Promise<void>;
  setClientPermissions(fingerprint: string, permissions: ClientPermissions): Promise<void>;
  setClientSettings(fingerprint: string, settings: ClientSettings): Promise<void>;
  /** Whether a device that has the Main console is offered Desktop Mode. */
  allowDesktopMode(fingerprint: string, allowed: boolean): Promise<void>;

  backup(): Promise<SettingsBackup>;
  /** What restoring `backup` would change. Fails for a file that is no backup. */
  checkBackup(backup: unknown): Promise<RestorePlan>;
  restoreBackup(backup: unknown, revision: string): Promise<Restored>;
  revokeClient(fingerprint: string): Promise<void>;

  /** The consoles. Sizes that are missing or old follow with a `consoles` event. */
  consoles(): Promise<ConsolesSnapshot>;
  createConsole(console: NewConsole): Promise<Console>;
  /** Applies from the console's next session. */
  changeConsole(id: string, settings: ConsoleSettings): Promise<Console>;
  /** Delete its settings, sign-ins and saves, and with `removeGames` its games too. */
  resetConsole(id: string, removeGames: boolean): Promise<void>;
  /** Delete it with its files. Fails while devices name it, unless `clearClients`. */
  deleteConsole(id: string, clearClients: boolean): Promise<void>;
  /**
   * Assign the devices with these fingerprints to the console, or with `HOST_CONSOLE` to the Main console, and
   * take it from all others. One that is left without any has the Main console.
   */
  setConsoleClients(id: string, clients: string[]): Promise<void>;
  /** The icons to choose from. */
  consoleIcons(): Promise<BuiltinIcon[]>;
  /** Make an icon of a picture. Returns it for `ConsoleSettings.icon`; until a console gets it, the server keeps it for an hour. */
  addConsoleIcon(picture: Blob): Promise<string>;
  /** `null` is the letter. */
  setMainConsoleIcon(icon: string | null): Promise<void>;
  /** Begin to copy it. `consoles.copy` tells how it goes. */
  copyConsole(id: string, copy: NewConsoleCopy): Promise<void>;
  /** Stop the copy that runs. Without one, forget how the last one ended. */
  cancelConsoleCopy(): Promise<void>;
  /** The games that consoles can share. */
  sharedGames(): Promise<SharedGamesSnapshot>;
  /** How long each console was played, up to now, and its most played games. */
  playTimes(): Promise<PlayTimesSnapshot>;

  loadConfig(): Promise<{ document: ConfigDocument; schema: ConfigSchema }>;
  validateConfig(values: ConfigValues): Promise<ValidationReport>;
  saveConfig(values: ConfigValues, revision: string): Promise<SaveOutcome>;

  library(): Promise<LibrarySnapshot>;
  rescanLibrary(): Promise<void>;
  setApplicationHidden(key: string, hidden: boolean): Promise<void>;

  recentEvents(): Promise<ServerEvent[]>;
  runHealthCheck(): Promise<HealthReport>;
  /** The redacted diagnostic report, as indented JSON text. */
  diagnosticReport(): Promise<string>;
  /** A redacted support bundle (`.tar.gz`). */
  supportBundle(): Promise<{ blob: Blob; name: string }>;

  history(limit: number, before?: number): Promise<HistoryPage>;
  historyEntry(id: number): Promise<HistoryEntry>;
  clearHistory(): Promise<void>;

  updates(): Promise<UpdateStatus>;
  checkUpdates(): Promise<UpdateStatus>;
  updateSettings(automatic: boolean, channel: UpdateStatus["channel"]): Promise<UpdateStatus>;
  dismissUpdate(version: string): Promise<UpdateStatus>;

  /** A token to stream to this browser (see the Play page). */
  streamToken(): Promise<StreamToken>;

  /** Follow live state; returns the function that stops following. */
  stream(handlers: StreamHandlers): () => void;
}

export function errorMessage(error: unknown): string {
  if (error && typeof error === "object" && "message" in error) {
    return String((error as UiError).message);
  }
  return String(error);
}

export function errorKind(error: unknown): string {
  if (error && typeof error === "object" && "kind" in error) {
    return String((error as UiError).kind);
  }
  return "failed";
}
