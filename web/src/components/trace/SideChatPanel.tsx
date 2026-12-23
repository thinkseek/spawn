import { CornerDownLeft, MessageCircleQuestion, Quote } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { postSideChat } from "../../api";
import {
  COMPOSER_QUOTE_EVENT,
  SIDE_CHAT_MAX_QUESTION,
  composerQuote,
  seededQuestion,
  sideChatAnswer,
  sideChatRequest,
  stashComposerQuote,
  type SideChatLifecycle,
  type SideChatTurn,
} from "../../sideChat";
import { CloseBtn, FOCUS_RING_INSET, cx, tr, useLocale } from "../ui";

export function SideChatPanel(p: {
  sessionId: string;
  state: Exclude<SideChatLifecycle, { kind: "discarded" }>;
  context: () => string;
  onAnswered: (turn: SideChatTurn) => void;
  onClose: () => void;
}) {
  const { sessionId, state, context, onAnswered, onClose } = p;
  const { locale } = useLocale();
  const excerpt = state.kind === "draft_empty" ? state.quotedExcerpt : null;
  const [question, setQuestion] = useState(() => seededQuestion(excerpt));
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [quoted, setQuoted] = useState<number | null>(null);
  const area = useRef<HTMLTextAreaElement>(null);
  const aborts = useRef<AbortController | null>(null);
  useEffect(() => () => aborts.current?.abort(), []);
  useEffect(() => {
    const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    if (excerpt) setQuestion(seededQuestion(excerpt));
    area.current?.focus({ preventScroll: true });
    return () => {
      prev?.focus?.({ preventScroll: true });
    };
  }, [excerpt]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);
  const turns = state.kind === "active_read_only" ? state.turns : [];

  const ask = async () => {
    const text = question.trim();
    if (pending || !text || text.length > SIDE_CHAT_MAX_QUESTION) return;
    const controller = new AbortController();
    aborts.current = controller;
    setPending(true);
    setError(null);
    try {
      const answer = await postSideChat(sessionId, sideChatRequest(context(), turns, text), controller.signal);
      const verdict = sideChatAnswer(answer.status, answer.body);
      if (verdict.ok) {
        onAnswered({ question: text, answer: verdict.answer });
        setQuestion("");
      } else {
        setError(verdict.error);
      }
    } catch {
      // Aborted on close.
    } finally {
      if (!controller.signal.aborted) setPending(false);
    }
  };

  const quote = (at: number, answer: string) => {
    try {
      stashComposerQuote(window.sessionStorage, sessionId, composerQuote(answer));
      window.dispatchEvent(new CustomEvent(COMPOSER_QUOTE_EVENT, { detail: sessionId }));
      setQuoted(at);
    } catch {
      setError(tr(locale, "无法写入回复框", "Could not reach the reply box"));
    }
  };

  return (
    <aside
      role="dialog"
      aria-label={tr(locale, "侧聊（只读）", "Side chat (read-only)")}
      data-testid="side-chat"
      data-side-chat=""
      className="absolute inset-0 z-20 flex min-h-0 flex-col border-l border-surface-border bg-surface sm:left-auto sm:w-80 sm:shadow-overlay xl:static xl:shrink-0 xl:shadow-none"
    >
      <header className="flex h-10 shrink-0 items-center gap-2 border-b border-surface-border px-3">
        <MessageCircleQuestion size={14} className="text-info" aria-hidden="true" />
        <span className="text-caption font-semibold text-foreground">{tr(locale, "侧聊", "Side chat")}</span>
        <span className="rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground">
          {tr(locale, "只读 · 不进入主线", "read-only · not sent to the session")}
        </span>
        <CloseBtn
          onClick={onClose}
          label={tr(locale, "关闭侧聊", "Close side chat")}
          size={14}
          className="ml-auto"
        />
      </header>
      <ol className="min-h-0 flex-1 space-y-3 overflow-y-auto p-3 text-caption">
        {turns.length === 0 && (
          <li className="text-faint-foreground">
            {tr(
              locale,
              "基于当前会话摘要提问；不会打断或写入主会话。未提问就关闭不会留下任何记录。",
              "Ask about this session from its summary; nothing interrupts or reaches it. Closing before asking leaves nothing behind.",
            )}
          </li>
        )}
        {turns.map((turn, at) => (
          <li key={at} className="space-y-1.5">
            <p className="whitespace-pre-wrap break-words rounded bg-inset px-2 py-1.5 text-foreground">{turn.question}</p>
            <p className="whitespace-pre-wrap break-words text-muted-foreground">{turn.answer}</p>
            <button
              type="button"
              onClick={() => quote(at, turn.answer)}
              className={cx(
                "inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium text-info hover:bg-surface-hover pointer-coarse:min-h-10",
                FOCUS_RING_INSET,
              )}
            >
              <Quote size={11} aria-hidden="true" />
              {quoted === at
                ? tr(locale, "已引用到回复框", "Quoted into the reply box")
                : tr(locale, "引用回填到回复框", "Quote into reply box")}
            </button>
          </li>
        ))}
      </ol>
      <form
        className="shrink-0 border-t border-surface-border p-2"
        onSubmit={(event) => {
          event.preventDefault();
          void ask();
        }}
      >
        {error && <p className="mb-1.5 break-words text-micro text-destructive">{error}</p>}
        <div className="flex items-end gap-1.5">
          <textarea
            ref={area}
            rows={3}
            value={question}
            disabled={pending}
            maxLength={SIDE_CHAT_MAX_QUESTION}
            aria-label={tr(locale, "侧聊问题", "Side question")}
            placeholder={tr(locale, "追问细节… Enter 发送", "Ask a side question… Enter sends")}
            onChange={(event) => setQuestion(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
                event.preventDefault();
                void ask();
              }
            }}
            className="min-w-0 flex-1 resize-none rounded border border-surface-border bg-surface px-2 py-1.5 text-caption text-foreground placeholder:text-faint-foreground"
          />
          <button
            type="submit"
            disabled={pending || question.trim() === ""}
            aria-label={tr(locale, "发送侧聊问题", "Ask")}
            className={cx(
              "inline-flex h-8 items-center rounded bg-surface-selected px-2 text-foreground disabled:opacity-50 pointer-coarse:h-10 pointer-coarse:px-3",
              FOCUS_RING_INSET,
            )}
          >
            <CornerDownLeft size={13} />
          </button>
        </div>
        {pending && <p className="mt-1 text-micro text-faint-foreground">{tr(locale, "思考中…", "Thinking…")}</p>}
      </form>
    </aside>
  );
}
