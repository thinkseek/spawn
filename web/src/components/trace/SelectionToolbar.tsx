import { MessageCircleQuestion, Quote } from "lucide-react";
import { useEffect, useState, type RefObject } from "react";

import { COMPOSER_QUOTE_EVENT, composerQuote, stashComposerQuote } from "../../sideChat";
import { FOCUS_RING_INSET, cx, tr, useLocale } from "../ui";

/** Where the pill sits for a selection rect (viewport px): centred above
 * it, or below when the top edge is too close, and kept on screen. */
export function selectionPillAt(rect: Pick<DOMRect, "top" | "bottom" | "left" | "width">, viewportWidth: number) {
  const below = rect.top < 48;
  const left = Math.min(Math.max(rect.left + rect.width / 2, 120), Math.max(120, viewportWidth - 120));
  return { top: below ? rect.bottom + 8 : rect.top - 8, left, below };
}

/** A floating "Ask in Side Chat" / "Quote" pill over text selected inside a
 * turn card of `scope`; a collapsed selection, a scroll or Escape hides it. */
export function SelectionToolbar(props: { scope: RefObject<HTMLElement | null>; sessionId: string; onAsk: (excerpt: string) => void }) {
  const { scope, sessionId, onAsk } = props;
  const { locale } = useLocale();
  const [pill, setPill] = useState<(ReturnType<typeof selectionPillAt> & { text: string }) | null>(null);

  useEffect(() => {
    const hide = () => setPill(null);
    const onSelection = () => {
      const selection = window.getSelection();
      const text = selection?.toString().trim() ?? "";
      if (!selection || selection.isCollapsed || selection.rangeCount === 0 || text === "") return hide();
      const range = selection.getRangeAt(0);
      const node = range.commonAncestorContainer;
      const element = node instanceof Element ? node : node.parentElement;
      if (!element?.closest("[data-turn-id]") || !scope.current?.contains(element)) return hide();
      setPill({ text, ...selectionPillAt(range.getBoundingClientRect(), window.innerWidth) });
    };
    const onKey = (event: KeyboardEvent) => event.key === "Escape" && hide();
    document.addEventListener("selectionchange", onSelection);
    window.addEventListener("scroll", hide, true);
    window.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("selectionchange", onSelection);
      window.removeEventListener("scroll", hide, true);
      window.removeEventListener("keydown", onKey);
    };
  }, [scope]);

  if (!pill) return null;
  const act = (run: (text: string) => void) => {
    run(pill.text);
    setPill(null);
    window.getSelection()?.removeAllRanges();
  };
  const quote = (text: string) => {
    stashComposerQuote(window.sessionStorage, sessionId, composerQuote(text));
    window.dispatchEvent(new CustomEvent(COMPOSER_QUOTE_EVENT, { detail: sessionId }));
  };
  const button = cx("inline-flex items-center gap-1 rounded-chip px-2 py-1 text-micro font-medium hover:bg-surface-hover", FOCUS_RING_INSET);

  return (
    <div
      role="toolbar"
      data-selection-toolbar=""
      aria-label={tr(locale, "选中文字操作", "Selection actions")}
      // Keep the selection alive while a button is pressed.
      onMouseDown={(event) => event.preventDefault()}
      className={cx(
        "fixed z-50 flex -translate-x-1/2 items-center gap-0.5 rounded-chip border border-surface-border bg-surface p-0.5 shadow-card",
        !pill.below && "-translate-y-full",
      )}
      style={{ top: pill.top, left: pill.left }}
    >
      <button type="button" className={cx(button, "text-info")} onClick={() => act(onAsk)}>
        <MessageCircleQuestion size={12} aria-hidden="true" />
        {tr(locale, "侧聊追问", "Ask in Side Chat")}
      </button>
      <button type="button" className={cx(button, "text-foreground")} onClick={() => act(quote)}>
        <Quote size={12} aria-hidden="true" />
        {tr(locale, "引用回复", "Quote")}
      </button>
    </div>
  );
}
