// Named terminal keys and sidebar search slash shortcut.
import { KEY_LABEL } from "./commands.ts";

export type KeyName = "escape" | "up" | "down" | "left" | "right" | "enter" | "y" | "n";
export const KEY_NAMES: readonly KeyName[] = [
  "escape",
  "up",
  "down",
  "left",
  "right",
  "enter",
  "y",
  "n",
];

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

export interface KeyPress {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  repeat: boolean;
  onPanel: boolean;
  isComposing?: boolean;
  armed: boolean;
}

export type PanelKey = { send: KeyName } | { arm: true } | null;

export function panelKey(press: KeyPress): PanelKey {
  if (!press.onPanel || press.repeat || press.isComposing) return null;
  if (press.ctrlKey || press.altKey || press.metaKey) return null;
  if (!press.armed) return press.key === "Enter" ? { arm: true } : null;
  const name = BY_EVENT_KEY[press.key];
  return name ? { send: name } : null;
}

export interface PanelClick {
  button: number;
  modified: boolean;
  selected: boolean;
  inside: boolean;
}

export const clickArms = (c: PanelClick): boolean =>
  c.button === 0 && !c.modified && !c.selected && c.inside;

export function keyName(press: KeyPress): KeyName | null {
  const effect = panelKey(press);
  return effect && "send" in effect ? effect.send : null;
}

export const keyLabel = (name: KeyName): string => KEY_LABEL[name] ?? name;

export const keyHint = (to: string, locale: "zh" | "en" = "en"): string => {
  const keys = KEY_NAMES.map(keyLabel).join(" ");
  return locale === "zh" ? `按键发送给 ${to}：${keys}` : `Keys go to ${to}: ${keys}`;
};

export const armHint = (to: string, locale: "zh" | "en" = "en"): string =>
  locale === "zh"
    ? `点击屏幕或按 Enter，即可向 ${to} 发送按键`
    : `Click the screen or press Enter to send keys to ${to}`;

export interface PagePress {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  inText: boolean;
  armed: boolean;
  modal: boolean;
}

export const slashFocusesSearch = (p: PagePress): boolean =>
  p.key === "/" && !p.ctrlKey && !p.altKey && !p.metaKey && !p.inText && !p.armed && !p.modal;

export function focusOf(
  element: Element | null,
  page: Pick<Document, "querySelector"> = document,
): { inText: boolean; armed: boolean; modal: boolean } {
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
