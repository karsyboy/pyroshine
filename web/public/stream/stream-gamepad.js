// Gamepad API "standard" mapping to Moonlight button flags (bit 16 and up go in the second field).
const PAD_BUTTONS = [
  0x1000, 0x2000, 0x4000, 0x8000, // A B X Y
  0x0100, 0x0200, 0, 0, // LB RB (LT and RT are analog)
  0x0020, 0x0010, 0x0040, 0x0080, // back start LS RS
  0x0001, 0x0002, 0x0004, 0x0008, // dpad up down left right
  0x0400, // home
];

export function mappedButton(index, kind) {
  // Button 17 is outside the standard mapping. Recognize it only for PlayStation.
  if (index === 17 && kind === 2) return 0x100000;
  return PAD_BUTTONS[index] ?? 0;
}

export function gamepadMetadata(pad) {
  const id = pad.id.toLowerCase();
  const ids = id.match(/vendor:\s*([0-9a-f]{4})\s+product:\s*([0-9a-f]{4})\b/)
    ?? id.match(/^([0-9a-f]{4})-([0-9a-f]{4})-/);
  const [, vendor, product] = ids ?? [];
  const kind = vendor === "054c" || /\b(?:playstation|dualshock|dualsense)\b/.test(id) ? 2
    : vendor === "057e" || /\bnintendo\b/.test(id) ? 3
    : vendor === "045e" || /\bxbox\b/.test(id) ? 1 : 0;
  // Use the existing Edge wire subtype only for Sony's exact VID/PID.
  const edge = vendor === "054c" && product === "0df2";
  const analogTriggers = pad.buttons.length > 7 ? 0x01 : 0;
  const rumble = pad.vibrationActuator?.playEffect ? 0x02 : 0;
  const supportedButtons = Array.from(pad.buttons).reduce((mask, _, i) => mask | mappedButton(i, kind), 0);
  return { kind, capabilities: analogTriggers | rumble | (edge ? 0x200 : 0), supportedButtons };
}
