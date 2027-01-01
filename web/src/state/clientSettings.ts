import type { ClientSettings } from "../api/types";

/// What one change sets, from the settings as they are when it is sent.
export type SettingsChange = (settings: ClientSettings) => Partial<ClientSettings>;

/// Saves one client's settings. Each request replaces all of them, so only one runs at a time: a change
/// made meanwhile waits, and builds on what the server accepted. Otherwise it would be lost or take an
/// earlier change back.
export class ClientSettingsQueue {
  private waiting: { change: SettingsChange; done: (saved: boolean) => void }[] = [];
  private saving = false;
  private saved: ClientSettings;

  /// `send` says whether the server accepted the settings, `changed` is called when `settings` differs.
  constructor(
    private snapshot: ClientSettings,
    private send: (settings: ClientSettings) => Promise<boolean>,
    private changed: () => void,
  ) {
    this.saved = snapshot;
  }

  /// Takes the settings of the latest client list. What the server accepted counts until a newer list arrives.
  receive(snapshot: ClientSettings) {
    if (snapshot === this.snapshot) return;
    this.snapshot = snapshot;
    this.saved = snapshot;
  }

  /// The settings with every change that is still on its way.
  get settings(): ClientSettings {
    return this.waiting.reduce((settings, { change }) => ({ ...settings, ...change(settings) }), this.saved);
  }

  /// Whether the server accepted the change. A refused one is taken back; those after it are still sent.
  change(change: SettingsChange): Promise<boolean> {
    return new Promise((done) => {
      this.waiting.push({ change, done });
      this.changed();
      if (!this.saving) void this.save();
    });
  }

  private async save() {
    this.saving = true;
    for (let next = this.waiting[0]; next; next = this.waiting[0]) {
      const settings = { ...this.saved, ...next.change(this.saved) };
      const accepted = await this.send(settings);
      if (accepted) this.saved = settings;
      this.waiting.shift();
      next.done(accepted);
      this.changed();
    }
    this.saving = false;
  }
}
