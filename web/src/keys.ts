/* Named keys for an agent (backlog P1): Esc, the arrows, Enter, Y and N,
 * sent from the terminal panel as recorded commands of their own
 * (`POST /api/sessions/<id>/key`), never as text. A key goes only while the
 * terminal panel itself has focus and is armed: never from a text box,
 * never with Ctrl, Alt or Meta (the browser's and the page's shortcuts), and
 * never an auto-repeat (a held arrow would queue a command per repeat).
 *
 * Armed (backlog P11): focus alone sends nothing, so a reader who tabs into
 * the panel, or presses Esc to close the drawer, sends no key to the agent.
 * A deliberate click into the panel arms it (clickArms: a plain primary
 * click inside the text that selected nothing, so neither a scrollbar drag
 * nor selecting text to copy arms it), and so does Enter on the focused
 * panel (the keyboard's click); the panel then shows that keys go to the
 * agent. Blur, a click outside, or the keys going to another agent disarms
 * it. While it is not armed,
 * Esc closes the drawer and the arrows scroll, as on any page. Pure, tested
 * in web/test/keys.test.ts. */

import { KEY_LABEL } from "./commands.ts";

/** A key the server takes, by its name in the action. */
export type KeyName = "escape" | "up" | "down" | "left" | "right" | "enter" | "y" | "n";

/** The keys in the order the hint lists them. */
export const KEY_NAMES: readonly KeyName[] = ["escape", "up", "down", "left", "right", "enter", "y", "n"];

/** `KeyboardEvent.key` to the key's name. */
const BY_EVENT_KEY: Record<string, KeyName> = {
  Escape: "escape",
  ArrowUp: "up",
  ArrowDown: "down",
  ArrowLeft: "left",
  ArrowRight: "right",
  Enter: "enter",
  y: "y",
  Y: "y",
  n: "n",
  N: "n",
};

/** What `keyName` reads of a keydown. */
export interface KeyPress {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  repeat: boolean;
  /** The event's target is the terminal panel itself, not a control in it
   * (a text box, a button, a tab). */
  onPanel: boolean;
  /** A composition (an input method) is in progress. */
  isComposing?: boolean;
  /** The panel was armed by a click (or Enter) since it took focus. */
  armed: boolean;
}

/** What a keydown on the panel does: send a named key, arm the panel, or
 * nothing (the page has it: Esc closes the drawer, an arrow scrolls). */
export type PanelKey = { send: KeyName } | { arm: true } | null;

/** The keydown's effect on the panel (see the module comment). */
export function panelKey(press: KeyPress): PanelKey {
  if (!press.onPanel || press.repeat || press.isComposing) return null;
  if (press.ctrlKey || press.altKey || press.metaKey) return null;
  if (!press.armed) return press.key === "Enter" ? { arm: true } : null;
  const name = BY_EVENT_KEY[press.key];
  return name ? { send: name } : null;
}

/** What `clickArms` reads of a click on the panel. */
export interface PanelClick {
  /** `MouseEvent.button`: 0 is the primary button. */
  button: number;
  /** Ctrl, Alt, Meta or Shift was held (Shift extends a selection). */
  modified: boolean;
  /** The page has a selection after the click: it was a drag that selected
   * text (or a double click that selected a word), not a plain click. */
  selected: boolean;
  /** The click fell inside the panel's client area, not on its scrollbar
   * (or border). */
  inside: boolean;
}

/** A click that arms the panel: a plain primary click inside the text that
 * selected nothing. */
export function clickArms(click: PanelClick): boolean {
  return click.button === 0 && !click.modified && !click.selected && click.inside;
}

/** The named key a keydown sends, or null when it sends none. */
export function keyName(press: KeyPress): KeyName | null {
  const effect = panelKey(press);
  return effect && "send" in effect ? effect.send : null;
}

/** The key as the page shows it: `Esc`, `↑`, `Enter`, `Y`. */
export function keyLabel(name: KeyName): string {
  return KEY_LABEL[name] ?? name;
}

/** The line under an armed panel. */
export function keyHint(to: string, locale: "zh" | "en" = "en"): string {
  const keys = KEY_NAMES.map(keyLabel).join(" ");
  return locale === "zh" ? `按键发送给 ${to}：${keys}` : `Keys go to ${to}: ${keys}`;
}

/** The line under a focused panel that is not armed. */
export function armHint(to: string, locale: "zh" | "en" = "en"): string {
  return locale === "zh"
    ? `点击屏幕或按 Enter，即可向 ${to} 发送按键`
    : `Click the screen or press Enter to send keys to ${to}`;
}

/** What `slashFocusesSearch` reads of a keydown anywhere on the page. */
export interface PagePress {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  /** Focus is in a text box: an input, a textarea, a select or an
   * editable element, where "/" is a character. */
  inText: boolean;
  /** Focus is on an armed terminal panel (P11): its keys are the agent's. */
  armed: boolean;
  /** A modal dialog is open (the agent drawer, aria-modal): the search sits
   * under its backdrop, so focus must not leave the dialog for it. */
  modal: boolean;
}

/** "/" focuses the sidebar's search (one name, design §4.5), unless the
 * reader is typing (a text box), the terminal panel is armed, or a modal
 * dialog is open (the search is under its backdrop), and never with a
 * modifier (the browser's and the page's shortcuts). */
export function slashFocusesSearch(press: PagePress): boolean {
  if (press.key !== "/") return false;
  if (press.ctrlKey || press.altKey || press.metaKey) return false;
  return !press.inText && !press.armed && !press.modal;
}

/** Where focus is, and whether a modal dialog is open, as
 * `slashFocusesSearch` reads them. */
export function focusOf(element: Element | null, page: Pick<Document, "querySelector"> = document): { inText: boolean; armed: boolean; modal: boolean } {
  // Any open modal counts, wherever focus is (it can rest on the body).
  const modal = page.querySelector('[aria-modal="true"]') !== null;
  if (!element) return { inText: false, armed: false, modal };
  const tag = element.tagName;
  const editable = (element as HTMLElement).isContentEditable === true;
  return {
    inText: tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || editable,
    armed: element.closest('[data-keys="armed"]') !== null,
    modal,
  };
}

// ---------------------------------------------------------------------------
// Wave 5 Track 5B / issue #384 Part B: the keyboard-first `needs_you`
// triage layer over ActionRequired. The pure intent mapping lives here so it
// is unit-tested with the rest of keys.ts; the state machine and the CLI
// command live in triage.ts.
// ---------------------------------------------------------------------------

/** The triage gestures the key layer can produce. */
export type TriageIntent =
  | { kind: "next" }
  | { kind: "prev" }
  | { kind: "togglePreview" }
  | { kind: "armRight" }
  | { kind: "armWrong" }
  | { kind: "confirm" }
  | { kind: "cancel" }
  | null;

/** What `triageKeyIntent` reads of a window keydown. */
export interface TriagePress {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  /** A held key auto-repeat must not move the selection or re-arm. */
  repeat: boolean;
  /** Focus is inside an input/textarea/select/contentEditable. */
  inText: boolean;
  /** A modal (`[aria-modal="true"]`) is open. */
  modal: boolean;
  /** An input-method composition is in progress. */
  isComposing?: boolean;
  /** A two-step judgment arm is currently pending on the active card. */
  armed: boolean;
}

function normalizedKey(key: string): string {
  // `KeyboardEvent.key` is "j" or "J" depending on Shift/Caps; the triage
  // bindings are lowercase letters regardless of Shift (Shift+J is not a
  // binding and carries no modifier flag in the guard set).
  return key.length === 1 ? key.toLowerCase() : key;
}

/** Map one keydown to a triage intent, applying the strict ignore rules:
 * auto-repeat, IME composition, Ctrl/Alt/Meta, text fields and open modals
 * all yield `null`. While an arm is pending, Enter/Space confirm and Esc
 * cancels; `r`/`w` switch the verdict and j/k/arrows move (the reducer
 * drops the arm on movement). Outside an arm, j/k and the arrow pair move
 * the roving selection, Enter/Space/`d` toggle the inline preview, and
 * `r`/`w` arm the right/wrong judgment. */
export function triageKeyIntent(press: TriagePress): TriageIntent {
  if (press.repeat || press.isComposing) return null;
  if (press.ctrlKey || press.altKey || press.metaKey) return null;
  if (press.inText || press.modal) return null;

  const key = normalizedKey(press.key);

  if (press.armed) {
    if (key === "Enter" || key === " ") return { kind: "confirm" };
    if (key === "Escape") return { kind: "cancel" };
    if (key === "r") return { kind: "armRight" };
    if (key === "w") return { kind: "armWrong" };
    if (key === "j" || key === "ArrowDown") return { kind: "next" };
    if (key === "k" || key === "ArrowUp") return { kind: "prev" };
    return null;
  }

  switch (key) {
    case "j":
    case "ArrowDown":
      return { kind: "next" };
    case "k":
    case "ArrowUp":
      return { kind: "prev" };
    case "Enter":
    case " ":
    case "d":
      return { kind: "togglePreview" };
    case "r":
      return { kind: "armRight" };
    case "w":
      return { kind: "armWrong" };
    default:
      return null;
  }
}
