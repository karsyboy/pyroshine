import { describe, expect, it, vi } from "vitest";
import type { AutoHdrTuning, ClientSettings } from "../api/types";
import { ClientSettingsQueue, type SettingsChange } from "./clientSettings";

const stored: ClientSettings = {
  max_bitrate_kbps: 20000, adaptive_bitrate: null, frame_limit: null, night_mode: null, headphone_surround: null,
  profile: null, profile_choices: [], desktop_mode: true,
};

/// A queue whose requests the test answers, in order.
function queueOf(settings = stored) {
  const sent: ClientSettings[] = [];
  const answers: ((accepted: boolean) => void)[] = [];
  const queue = new ClientSettingsQueue(settings, (value) => {
    sent.push(value);
    return new Promise((answer) => answers.push(answer));
  }, () => {});
  const answer = async (accepted: boolean) => {
    answers.shift()!(accepted);
    await new Promise((resolve) => setTimeout(resolve));
  };
  return { queue, sent, answer };
}

const tune = (tuning: AutoHdrTuning): SettingsChange => ({ stream_profile }) => ({
  stream_profile: { family: "auto", compatibility: "auto", ...stream_profile, auto_hdr_tuning: { ...stream_profile?.auto_hdr_tuning, ...tuning } },
});

describe("the changes of a client's settings", () => {
  it("are sent one after the other, each with those before it", async () => {
    const { queue, sent, answer } = queueOf();
    const peak = queue.change(tune({ peak_nits: 800 }));
    const white = queue.change(tune({ sdr_white_nits: 250 }));
    const night = queue.change(() => ({ night_mode: true }));
    expect(sent).toHaveLength(1);
    expect(queue.settings.stream_profile?.auto_hdr_tuning).toEqual({ peak_nits: 800, sdr_white_nits: 250 });
    expect(queue.settings.night_mode).toBe(true);

    await answer(true);
    expect(await peak).toBe(true);
    expect(sent[1].stream_profile?.auto_hdr_tuning).toEqual({ peak_nits: 800, sdr_white_nits: 250 });
    expect(sent[1].night_mode).toBeNull();
    await answer(true);
    await answer(true);
    expect(await Promise.all([white, night])).toEqual([true, true]);
    expect(sent).toHaveLength(3);
    expect(sent[2]).toEqual(queue.settings);
  });

  it("outlast a refused one, which is taken back", async () => {
    const { queue, sent, answer } = queueOf();
    const peak = queue.change(tune({ peak_nits: 800 }));
    const white = queue.change(tune({ sdr_white_nits: 250 }));
    await answer(false);
    expect(await peak).toBe(false);
    await answer(true);
    expect(await white).toBe(true);
    expect(sent[1].stream_profile?.auto_hdr_tuning).toEqual({ sdr_white_nits: 250 });
    expect(queue.settings).toEqual(sent[1]);
  });

  it("stay while a client list arrives, and a later list counts again", async () => {
    const { queue, sent, answer } = queueOf();
    void queue.change(() => ({ night_mode: true }));
    void queue.change(() => ({ max_bitrate_kbps: 50000 }));
    queue.receive({ ...stored });
    expect(queue.settings).toMatchObject({ night_mode: true, max_bitrate_kbps: 50000 });
    await answer(true);
    // The list with the first change arrives while the second is on its way.
    const first = { ...stored, night_mode: true };
    queue.receive(first);
    queue.receive(first);
    expect(queue.settings.max_bitrate_kbps).toBe(50000);
    await answer(true);
    expect(sent[1]).toMatchObject({ night_mode: true, max_bitrate_kbps: 50000 });
    expect(queue.settings).toEqual(sent[1]);
    queue.receive({ ...stored, night_mode: false });
    expect(queue.settings.night_mode).toBe(false);
  });

  it("tell when what is shown differs", async () => {
    const changed = vi.fn();
    const queue = new ClientSettingsQueue(stored, async () => true, changed);
    const saved = queue.change(() => ({ night_mode: true }));
    expect(changed).toHaveBeenCalledTimes(1);
    await saved;
    expect(changed).toHaveBeenCalledTimes(2);
  });
});
