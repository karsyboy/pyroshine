import { useEffect, useRef, useState } from "react";

// Gamepad navigation for the Play page, like a console's menu: the D-pad or left stick moves, A
// plays, B goes back and Y or Start opens the stream settings. Standard-mapping buttons only.

export type PadAction = "left" | "right" | "up" | "down" | "accept" | "back" | "menu";

/** Moves repeat while held: after this delay, then at the interval. */
const REPEAT_DELAY_MS = 380;
const REPEAT_INTERVAL_MS = 110;
const MOVES = new Set<PadAction>(["left", "right", "up", "down"]);
const STICK = 0.6;

/** The actions a set of gamepads holds now. */
export function padActions(pads: readonly (Pick<Gamepad, "buttons" | "axes"> | null)[]): Set<PadAction> {
  const actions = new Set<PadAction>();
  for (const pad of pads) {
    if (!pad) continue;
    const pressed = (index: number) => pad.buttons[index]?.pressed ?? false;
    const [x = 0, y = 0] = pad.axes;
    if (pressed(14) || x < -STICK) actions.add("left");
    if (pressed(15) || x > STICK) actions.add("right");
    if (pressed(12) || y < -STICK) actions.add("up");
    if (pressed(13) || y > STICK) actions.add("down");
    if (pressed(0)) actions.add("accept");
    if (pressed(1)) actions.add("back");
    if (pressed(3) || pressed(9)) actions.add("menu");
  }
  return actions;
}

/**
 * Calls `onAction` for each press while `enabled` and this page has focus, and returns whether a
 * gamepad is connected. A button already held when listening starts (the A that ended a stream)
 * counts only after it is released. Browsers expose a gamepad after its first press on the page.
 */
export function useGamepadActions(enabled: boolean, onAction: (action: PadAction) => void): boolean {
  const [connected, setConnected] = useState(false);
  const callback = useRef(onAction);
  callback.current = onAction;

  useEffect(() => {
    const update = () => setConnected((navigator.getGamepads?.() ?? []).some(Boolean));
    update();
    window.addEventListener("gamepadconnected", update);
    window.addEventListener("gamepaddisconnected", update);
    return () => {
      window.removeEventListener("gamepadconnected", update);
      window.removeEventListener("gamepaddisconnected", update);
    };
  }, []);

  useEffect(() => {
    if (!enabled || !connected) return;
    // When each held action fires next; Infinity: wait for its release.
    const held = new Map<PadAction, number>();
    let primed = false;
    let frame = 0;
    const loop = (now: number) => {
      frame = requestAnimationFrame(loop);
      if (document.hidden || !document.hasFocus()) {
        primed = false;
        return;
      }
      const active = padActions(navigator.getGamepads?.() ?? []);
      for (const action of [...held.keys()]) if (!active.has(action)) held.delete(action);
      for (const action of active) {
        const due = held.get(action);
        if (!primed) {
          held.set(action, Infinity);
        } else if (due === undefined) {
          held.set(action, MOVES.has(action) ? now + REPEAT_DELAY_MS : Infinity);
          callback.current(action);
        } else if (now >= due) {
          held.set(action, now + REPEAT_INTERVAL_MS);
          callback.current(action);
        }
      }
      primed = true;
    };
    frame = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(frame);
  }, [enabled, connected]);

  return connected;
}
