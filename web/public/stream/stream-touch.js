// Pyroshine's controls for the browser stream on a phone or tablet: a menu button that is always in
// reach, the device's own keyboard with a row of the keys it lacks, the size and strength of the
// on-screen controller, and the system's Back. stream.js creates it on touch devices; its stream
// bar becomes the menu.

/// Windows virtual-key codes (what Moonlight sends) of the keys that a device's keyboard names but
/// cannot type as text.
const NAMED_KEYS = {
  Enter: 0x0d, Tab: 0x09, Escape: 0x1b, Delete: 0x2e, Home: 0x24, End: 0x23, PageUp: 0x21, PageDown: 0x22,
  ArrowLeft: 0x25, ArrowUp: 0x26, ArrowRight: 0x27, ArrowDown: 0x28,
};
const BACKSPACE = 0x08;
const SHIFT = 0xa0;

/// The keys of the row above the device's keyboard. A modifier stays down until the next key.
const ROW = [
  { label: "Esc", key: 0x1b }, { label: "Tab", key: 0x09 },
  { label: "Ctrl", modifier: 0x02, key: 0xa2 }, { label: "Alt", modifier: 0x04, key: 0xa4 },
  { label: "Shift", modifier: 0x01, key: 0xa0 }, { label: "Win", modifier: 0x08, key: 0x5b },
  { label: "←", name: "Left", key: 0x25 }, { label: "↑", name: "Up", key: 0x26 },
  { label: "↓", name: "Down", key: 0x28 }, { label: "→", name: "Right", key: 0x27 },
  { label: "Del", key: 0x2e }, { label: "Home", key: 0x24 }, { label: "End", key: 0x23 },
  ...Array.from({ length: 12 }, (_, i) => ({ label: `F${i + 1}`, key: 0x70 + i })),
];

/// What the hidden text field holds at rest: something to delete, since a device's keyboard reports
/// Backspace only as a change of the text.
const REST = "_".repeat(24);
/// Clear the field of typed text beyond this length, between words.
const LONGEST = 200;

/// How to turn `before` into `after` at the end of a text: how many characters to delete, then what
/// to type. Autocorrection, swipe typing and composition replace a whole word at once.
export function textEdit(before, after) {
  const a = Array.from(before), b = Array.from(after);
  let same = 0;
  while (same < a.length && same < b.length && a[same] === b[same]) same++;
  return { deletes: a.length - same, text: b.slice(same).join("") };
}

/// The keys that type punctuation, by virtual-key code: without and with Shift. As everywhere in the
/// protocol, a key is its position on a US keyboard.
const PUNCTUATION = {
  0x20: "  ", 0xc0: "`~", 0xbd: "-_", 0xbb: "=+", 0xdb: "[{", 0xdd: "]}", 0xdc: "\\|", 0xba: ";:", 0xde: "'\"", 0xbc: ",<", 0xbe: ".>", 0xbf: "/?",
  0x30: "0)", 0x31: "1!", 0x32: "2@", 0x33: "3#", 0x34: "4$", 0x35: "5%", 0x36: "6^", 0x37: "7&", 0x38: "8*", 0x39: "9(",
};

/// The key that types `character` on a US keyboard ({ code, shift }), or null. Keys work in every
/// application; the host types other characters as Ctrl+Shift+U codes, which few games take.
export function characterKey(character) {
  if (/^[a-z]$/i.test(character)) return { code: character.toUpperCase().charCodeAt(0), shift: character < "a" };
  if (character === "\n") return { code: 0x0d, shift: false };
  for (const [code, pair] of Object.entries(PUNCTUATION)) {
    const at = pair.indexOf(character);
    if (at >= 0) return { code: Number(code), shift: at === 1 };
  }
  // The curly quotes that a device's keyboard makes of straight ones.
  if ("\u2018\u2019".includes(character)) return characterKey("'");
  if ("\u201c\u201d".includes(character)) return characterKey('"');
  return null;
}

/// A saved percentage, or `fallback` when it is missing or out of range.
export function savedPercent(value, [low, high], fallback) {
  const number = Number(value);
  return value !== null && value !== "" && number >= low && number <= high ? number : fallback;
}

const PAD_SIZE = { key: "stream-pad-size", range: [70, 120], fallback: 100 };
const PAD_STRENGTH = { key: "stream-pad-strength", range: [30, 100], fallback: 100 };
const HINT_KEY = "stream-touch-hint";
/// The menu button is bright this long, then faint, so that it does not distract.
const HANDLE_BRIGHT_MS = 4000;
/// A window this much shorter than the page shows the device's keyboard.
const KEYBOARD_PX = 120;

const load = key => { try { return localStorage.getItem(key); } catch { return null; } };
const save = (key, value) => { try { localStorage.setItem(key, value); } catch { /* Private mode. */ } };

export class TouchControls {
  /// `actions`: key(down, code, modifiers), text(text), leave() (the system's Back, twice),
  /// focus() (give the stream the focus back), hint(text).
  constructor(root, bar, actions) {
    this.root = root;
    this.actions = actions;
    this.modifiers = new Set(); // The row's modifiers that wait for the next key.
    this.before = REST;
    this.listeners = [];
    root.classList.add("touch");

    const make = html => {
      const holder = document.createElement("div");
      holder.innerHTML = html;
      return holder.firstElementChild;
    };
    this.handle = make(`<button type="button" class="stream-handle" aria-label="Stream menu" aria-expanded="false"><span></span></button>`);
    this.backdrop = make(`<div class="stream-backdrop" aria-hidden="true"></div>`);
    this.field = make(`<input class="stream-typing" type="text" aria-label="Type on the computer" autocomplete="off" autocorrect="off" autocapitalize="off" spellcheck="false" enterkeyhint="enter" tabindex="-1">`);
    this.row = make(`<div class="stream-keys" role="toolbar" aria-label="Keys" hidden></div>`);
    for (const [index, item] of ROW.entries()) {
      const button = make(`<button type="button" data-index="${index}"></button>`);
      button.textContent = item.label;
      if (item.name) button.setAttribute("aria-label", item.name);
      if (item.modifier) button.setAttribute("aria-pressed", "false");
      this.row.append(button);
    }
    const close = make(`<button type="button" class="stream-keys-close">Done</button>`);
    this.row.append(close);
    this.sliders = make(`<div class="stream-sliders" hidden>
      <label>Controller size<input type="range" step="5" data-pad-setting="size"></label>
      <label>Controller visibility<input type="range" step="5" data-pad-setting="strength"></label>
    </div>`);
    bar.before(this.handle, this.backdrop);
    bar.append(this.sliders);
    root.append(this.field, this.row);
    this.bar = bar;

    this.on(this.handle, "click", () => this.setMenu(!this.menuOpen));
    this.on(this.backdrop, "pointerdown", e => { e.preventDefault(); this.setMenu(false); });
    // A press on the row must not take the focus from the text field, or the keyboard closes.
    this.on(this.row, "mousedown", e => e.preventDefault());
    this.on(this.row, "click", e => {
      const button = e.target.closest("button");
      if (button === close) this.closeKeyboard();
      else if (button) this.press(ROW[Number(button.dataset.index)], button);
    });
    this.on(this.field, "input", e => this.onInput(e));
    this.on(this.field, "compositionend", () => this.tidy());
    this.on(this.field, "blur", () => this.closeKeyboard());
    if (window.visualViewport) {
      this.on(window.visualViewport, "resize", () => this.layout());
      this.on(window.visualViewport, "scroll", () => this.layout());
    }
    for (const [name, setting] of [["size", PAD_SIZE], ["strength", PAD_STRENGTH]]) {
      const input = this.sliders.querySelector(`[data-pad-setting="${name}"]`);
      [input.min, input.max] = setting.range;
      input.value = savedPercent(load(setting.key), setting.range, setting.fallback);
      const apply = () => root.style.setProperty(`--pad-${name}`, String(Number(input.value) / 100));
      apply();
      this.on(input, "input", () => { apply(); save(setting.key, input.value); });
    }
    this.guardBack();
    this.wake();
  }

  on(target, type, handler) {
    target.addEventListener(type, handler);
    this.listeners.push([target, type, handler]);
  }

  // -- Menu --

  get menuOpen() { return this.root.classList.contains("bar-open"); }

  setMenu(open) {
    if (open) {
      this.closeKeyboard();
      if (this.hintTimer) { clearTimeout(this.hintTimer); this.hintTimer = null; this.actions.hint(""); }
    }
    this.root.classList.toggle("bar-open", open);
    this.handle.setAttribute("aria-expanded", String(open));
    this.wake();
  }

  /// Show the menu button brightly for a while.
  wake() {
    this.handle.classList.add("bright");
    clearTimeout(this.wakeTimer);
    this.wakeTimer = setTimeout(() => this.handle.classList.remove("bright"), HANDLE_BRIGHT_MS);
  }

  /// The first stream on this device: say what the menu button is for.
  introduce() {
    if (load(HINT_KEY)) return;
    save(HINT_KEY, "1");
    this.actions.hint("Tap the button at the top for the keyboard, the controller and more.");
    this.hintTimer = setTimeout(() => { this.hintTimer = null; this.actions.hint(""); }, 6000);
  }

  padShown(shown) { this.sliders.hidden = !shown; }

  // -- The system's Back --

  /// Back opens the menu; Back again leaves the stream. Without this, Back would change the page
  /// under the stream, or close the app.
  guardBack() {
    history.pushState({ ...history.state, stream: true }, "");
    this.guarded = true;
    this.on(window, "popstate", () => {
      if (!this.guarded) return;
      if (this.keyboardOpen || !this.menuOpen) {
        history.pushState({ ...history.state, stream: true }, "");
        if (this.keyboardOpen) this.closeKeyboard();
        else this.setMenu(true);
      } else {
        this.guarded = false;
        this.actions.leave();
      }
    });
  }

  // -- Keyboard --

  /// Show the device's keyboard. Must run in a user gesture.
  openKeyboard() {
    this.setMenu(false);
    this.rest();
    this.keyboardOpen = true;
    this.row.hidden = false;
    this.root.classList.add("typing");
    this.field.focus({ preventScroll: true });
    this.layout();
    // Where the browser does not report the keyboard (full screen in some), the row goes to the
    // top, so that the keyboard cannot cover it.
    clearTimeout(this.layoutTimer);
    this.layoutTimer = setTimeout(() => {
      this.unreported = this.keyboardOpen && this.covered() < KEYBOARD_PX;
      this.layout();
    }, 700);
  }

  closeKeyboard() {
    if (!this.keyboardOpen) return;
    this.keyboardOpen = false;
    this.unreported = false;
    this.reported = false;
    clearTimeout(this.layoutTimer);
    this.releaseModifiers();
    this.row.hidden = true;
    this.root.classList.remove("typing", "keys-top");
    this.root.style.removeProperty("--visible-height");
    this.field.blur();
    this.actions.focus();
  }

  /// How much of the page the device's keyboard covers, in CSS pixels.
  covered() {
    const visible = window.visualViewport;
    return visible ? Math.max(0, window.innerHeight - visible.height * visible.scale - visible.offsetTop) : 0;
  }

  /// Keep the picture and the row of keys above the device's keyboard.
  layout() {
    if (!this.keyboardOpen) return;
    const covered = this.covered();
    if (covered >= KEYBOARD_PX) { this.reported = true; this.unreported = false; }
    // The keyboard closed by itself (its own button, or Back on Android).
    else if (this.reported) { this.closeKeyboard(); return; }
    this.root.classList.toggle("keys-top", Boolean(this.unreported));
    this.root.style.setProperty("--visible-height", `${window.innerHeight - covered}px`);
  }

  rest() {
    this.field.value = REST;
    this.before = REST;
    this.field.setSelectionRange(REST.length, REST.length);
  }

  /// Start the field again when it runs out of text to delete, or fills up. Not in the middle of a
  /// word that the keyboard still composes: that would end it.
  tidy() {
    if (this.before.length < REST.length || this.before.length > LONGEST) this.rest();
  }

  onInput(e) {
    const after = this.field.value;
    const { deletes, text } = textEdit(this.before, after);
    this.before = after;
    for (let i = 0; i < deletes; i++) this.tap(BACKSPACE);
    if (text) this.type(text);
    if (!e.isComposing) this.tidy();
  }

  type(text) {
    for (const character of text) {
      const key = characterKey(character);
      if (!key) {
        this.releaseModifiers();
        this.actions.text(character);
      } else if (key.shift && !this.modifiers.size) {
        this.actions.key(true, SHIFT, 0x01);
        this.actions.key(true, key.code, 0x01);
        this.actions.key(false, key.code, 0x01);
        this.actions.key(false, SHIFT, 0);
      } else {
        // With a modifier of the row held, this is a shortcut: "C" is Ctrl+C, not Ctrl+Shift+C.
        this.tap(key.code);
      }
    }
  }

  /// A key event for the text field: true when it is handled here. Characters come as changes of
  /// the text (see onInput), since a device's keyboard reports no usable key codes.
  ownsKey(e, down) {
    if (e.target !== this.field) return false;
    // A shortcut on an attached keyboard goes on as key events.
    if (e.ctrlKey || e.altKey || e.metaKey) return false;
    const code = NAMED_KEYS[e.key];
    if (code !== undefined && !e.isComposing) {
      e.preventDefault();
      if (down) this.tap(code);
      if (e.key === "Enter") this.rest();
    }
    return true;
  }

  mask() {
    let mask = 0;
    for (const item of this.modifiers) mask |= item.modifier;
    return mask;
  }

  tap(code) {
    this.actions.key(true, code, this.mask());
    this.actions.key(false, code, this.mask());
    this.releaseModifiers();
  }

  press(item, button) {
    if (!item.modifier) { this.tap(item.key); return; }
    if (this.modifiers.has(item)) {
      this.modifiers.delete(item);
      this.actions.key(false, item.key, this.mask());
    } else {
      this.modifiers.add(item);
      this.actions.key(true, item.key, this.mask());
    }
    button.setAttribute("aria-pressed", String(this.modifiers.has(item)));
  }

  releaseModifiers() {
    for (const item of [...this.modifiers]) {
      this.modifiers.delete(item);
      this.actions.key(false, item.key, this.mask());
    }
    for (const button of this.row.querySelectorAll('[aria-pressed="true"]')) button.setAttribute("aria-pressed", "false");
  }

  // -- End --

  close() {
    for (const timer of [this.wakeTimer, this.hintTimer, this.layoutTimer]) clearTimeout(timer);
    this.closeKeyboard();
    for (const [target, type, handler] of this.listeners) target.removeEventListener(type, handler);
    // Take back the entry that Back would have used.
    if (this.guarded) { this.guarded = false; history.back(); }
  }
}
