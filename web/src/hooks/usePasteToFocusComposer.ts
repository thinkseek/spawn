import { useEffect, type RefObject } from "react";

/** Focus targets that own their keystrokes (paste, find): text fields,
 * terminals, dialogs, the Side Chat and the command palette. A stray paste
 * anywhere else goes to the composer. */
export const KEY_OWNER_SELECTOR =
  'input, textarea, select, [contenteditable]:not([contenteditable="false"]), .xterm, [role="dialog"], [data-side-chat], [data-command-palette]';

export function keyOwnedBy(element: Element | null): boolean {
  return typeof element?.closest === "function" && element.closest(KEY_OWNER_SELECTOR) !== null;
}

/** Redirects a Cmd/Ctrl+V pasted while focus is elsewhere into the mounted,
 * writable composer: focus it, put the caret at the end, and paste there.
 * The composer's own paste handler still folds large pastes; Cmd/Ctrl+Shift+V
 * inserts inline, as it does inside the composer. */
export function usePasteToFocusComposer(composer: RefObject<HTMLTextAreaElement | null>, enabled: boolean): void {
  useEffect(() => {
    if (!enabled) return;
    let inlineAt = -Infinity;
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.shiftKey && event.key.toLowerCase() === "v") inlineAt = event.timeStamp;
    };
    const onPaste = (event: ClipboardEvent) => {
      const area = composer.current;
      const text = event.clipboardData?.getData("text/plain") ?? "";
      if (!area || area.disabled || event.defaultPrevented || text === "" || event.target === area) return;
      if (keyOwnedBy(document.activeElement) || keyOwnedBy(event.target as Element | null)) return;
      event.preventDefault();
      area.focus();
      area.setSelectionRange(area.value.length, area.value.length);
      if (event.timeStamp - inlineAt > 1000) {
        // Offer the paste to the composer's handler; it folds a large one.
        const clipboardData = new DataTransfer();
        clipboardData.setData("text/plain", text);
        if (!area.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, cancelable: true, clipboardData }))) return;
      }
      document.execCommand("insertText", false, text);
    };
    window.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("paste", onPaste);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("paste", onPaste);
    };
  }, [composer, enabled]);
}
