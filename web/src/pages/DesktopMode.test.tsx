import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { DesktopPanel } from "./DesktopMode";

vi.mock("../state/daemon", () => ({ useDaemon: () => ({ connected: true }), useNow: () => 2000 }));
describe("managed desktop recovery", () => {
  it("shows exact mode, remote audio and a reconnect deadline", () => {
    const html = renderToStaticMarkup(<DesktopPanel status={{ supported: true, desktop: "kde", phase: "grace", reason: null, mode: { width: 1920, height: 1080, refresh_millihertz: 60000 }, grace_deadline_ms: 32000, audio_remote_only: true }} busy={false} onAuthorize={() => {}} onRestore={() => {}} />);
    expect(html).toContain("1920 × 1080 @ 60 Hz");
    expect(html).toContain("30 seconds");
    expect(html).toContain("Desktop sound is going to the client");
    expect(html).toContain("Restore desktop");
  });
  it("keeps recovery available when native support disappears", () => {
    const html = renderToStaticMarkup(<DesktopPanel status={{ supported: false, desktop: "gnome", phase: "recovery_required", reason: "Reconnect the missing monitor", mode: null, grace_deadline_ms: null, audio_remote_only: false }} busy={false} onAuthorize={() => {}} onRestore={() => {}} />);
    expect(html).toContain("Reconnect the missing monitor");
    expect(html).toContain("Restore desktop");
    expect(html).toMatch(/<button(?![^>]*disabled)[^>]*>Restore desktop<\/button>/);
  });
  it("explains how to turn Desktop Mode on instead of offering buttons that do nothing", () => {
    const html = renderToStaticMarkup(<DesktopPanel status={{ supported: true, desktop: "kde", phase: "disabled", reason: null, mode: null, grace_deadline_ms: null, audio_remote_only: false }} busy={false} onAuthorize={() => {}} onRestore={() => {}} />);
    expect(html).toContain("Turn on Desktop Mode above");
    expect(html).not.toContain("Authorize remote input</button>");
  });
});
