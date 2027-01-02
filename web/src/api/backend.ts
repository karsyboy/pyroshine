// The management API as the UI uses it; `http.ts` implements it against the
// Pyroshine server (`/api/v1/`).

import type {
  ClientDevice,
  ClientFamilyPreference,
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
  Profile,
  ProfileSettings,
  ProfilesSnapshot,
  HealthReport,
  HistoryEntry,
  HistoryPage,
  LibrarySnapshot,
  NewProfile,
  NewProfileCopy,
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
  TrueHdrStatus,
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
  profiles: ProfilesSnapshot;
  "config-saved": { revision: string; restart_required: boolean };
  stats: StreamStats;
  "server-event": ServerEvent;
  health: HealthReport;
  library: LibrarySnapshot;
  history: HistoryEntry;
  update: UpdateStatus;
  "true-hdr": TrueHdrStatus;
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
  approvePairing(clientId: string, request: string, pin: string, label: string, device?: ClientDevice | null, family?: ClientFamilyPreference): Promise<void>;
  rejectPairing(clientId: string, request: string): Promise<void>;
  createPairingLink(device?: ClientDevice | null): Promise<PairingLink>;
  withdrawPairingLink(): Promise<void>;
  renameClient(fingerprint: string, label: string): Promise<void>;
  setClientPermissions(fingerprint: string, permissions: ClientPermissions): Promise<void>;
  setClientSettings(fingerprint: string, settings: ClientSettings): Promise<void>;
  /** Whether a device that has the Main profile is offered Desktop Mode. */
  allowDesktopMode(fingerprint: string, allowed: boolean): Promise<void>;

  backup(): Promise<SettingsBackup>;
  /** What restoring `backup` would change. Fails for a file that is no backup. */
  checkBackup(backup: unknown): Promise<RestorePlan>;
  restoreBackup(backup: unknown, revision: string): Promise<Restored>;
  revokeClient(fingerprint: string): Promise<void>;

  /** The profiles. Sizes that are missing or old follow with a `profiles` event. */
  profiles(): Promise<ProfilesSnapshot>;
  createProfile(profile: NewProfile): Promise<Profile>;
  /** Applies from the profile's next session. */
  changeProfile(id: string, settings: ProfileSettings): Promise<Profile>;
  /** Delete its settings, sign-ins and saves, and with `removeGames` its games too. */
  resetProfile(id: string, removeGames: boolean): Promise<void>;
  /** Delete it with its files. Fails while devices name it, unless `clearClients`. */
  deleteProfile(id: string, clearClients: boolean): Promise<void>;
  /**
   * Assign the devices with these fingerprints to the profile, or with `HOST_PROFILE` to the Main profile, and
   * take it from all others. One that is left without any has the Main profile.
   */
  setProfileClients(id: string, clients: string[]): Promise<void>;
  /** The icons to choose from. */
  profileIcons(): Promise<BuiltinIcon[]>;
  /** Make an icon of a picture. Returns it for `ProfileSettings.icon`; until a profile gets it, the server keeps it for an hour. */
  addProfileIcon(picture: Blob): Promise<string>;
  /** `null` is the letter. */
  setMainProfileIcon(icon: string | null): Promise<void>;
  /** Give the profile, or with `HOST_PROFILE` the Main profile, a PIN of four digits, or with `null` none. */
  setProfilePin(id: string, pin: string | null): Promise<void>;
  /** Begin to copy it. `profiles.copy` tells how it goes. */
  copyProfile(id: string, copy: NewProfileCopy): Promise<void>;
  /** Stop the copy that runs. Without one, forget how the last one ended. */
  cancelProfileCopy(): Promise<void>;
  /** The games that profiles can share. */
  sharedGames(): Promise<SharedGamesSnapshot>;
  /** How long each profile was played, up to now, and its most played games. */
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

  trueHdr(): Promise<TrueHdrStatus>;
  /** Begin to download NVIDIA's TrueHDR runtime. Refused unless NVIDIA's terms were accepted. The `true-hdr` events tell how it goes. */
  downloadTrueHdr(acceptTerms: boolean): Promise<TrueHdrStatus>;
  /** Stop the download that runs. */
  cancelTrueHdr(): Promise<TrueHdrStatus>;
  /** Delete the runtime. Fails while the server has it loaded. */
  removeTrueHdr(): Promise<TrueHdrStatus>;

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
