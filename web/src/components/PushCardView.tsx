// Compact mobile terminal card opened from a Web Push notification.
// Approve/reject reuse the desktop POST /api/approvals/<session>/act path and
// the same same-origin session/Bearer auth; there are no unauthenticated URLs.
import { useEffect, useMemo, useRef, useState } from "react";

import { actVerdict } from "../approvals.ts";
import { apiHeaders, getAuthEpoch, postApprovalAct, reportUnauthorizedStatus, sameOriginFetch } from "../api.ts";
import { newKey } from "../input.ts";
import { cardFromHash, formatCost, type PushCard } from "../push.ts";
import { FOCUS_RING, cx, useLocale } from "./ui.tsx";

interface Choice {
  id: string;
  action: string;
  label: string;
}
interface ApprovalItem {
  id: string;
  session_id: string;
  options?: Choice[];
}

const STATUS: Record<PushCard["status"], { zh: string; en: string; className: string }> = {
  delivered: { zh: "已交付", en: "Delivered", className: "rounded-full bg-ok-tint px-2.5 py-1 text-micro font-semibold text-success" },
  failed: { zh: "失败", en: "Failed", className: "rounded-full bg-fail-tint px-2.5 py-1 text-micro font-semibold text-destructive" },
  needs_decision: { zh: "待决定", en: "Needs decision", className: "rounded-full bg-wait-tint px-2.5 py-1 text-micro font-semibold text-warning" },
};

export function PushCardView({ readOnly = true }: { readOnly?: boolean } = {}) {
  const [hash, setHash] = useState(() => window.location.hash);

  useEffect(() => {
    const sync = () => setHash(window.location.hash);
    sync();
    window.addEventListener("hashchange", sync);
    window.addEventListener("popstate", sync);
    return () => {
      window.removeEventListener("hashchange", sync);
      window.removeEventListener("popstate", sync);
    };
  }, []);

  const card = useMemo(() => cardFromHash(hash), [hash]);
  return <PushCardBody key={hash} card={card} readOnly={readOnly} />;
}

function PushCardBody({ card, readOnly }: { card: PushCard | null; readOnly: boolean }) {
  const { locale, t } = useLocale();
  const [item, setItem] = useState<ApprovalItem | null>(null);
  const [busy, setBusy] = useState<"allow" | "deny" | null>(null);
  const [answered, setAnswered] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (readOnly || !card || card.status !== "needs_decision" || !card.session_id) return;
    const controller = new AbortController();
    const ep = getAuthEpoch();
    sameOriginFetch("/api/approvals", {
      headers: apiHeaders(),
      signal: controller.signal,
    })
      .then((response) => {
        if (!response.ok) {
          if (!controller.signal.aborted && getAuthEpoch() === ep) reportUnauthorizedStatus(response.status);
          return null;
        }
        return response.json();
      })
      .then((raw: { items?: ApprovalItem[] } | null) => {
        if (controller.signal.aborted || getAuthEpoch() !== ep) return;
        const found = raw?.items?.find((row) => row.session_id === card.session_id) ?? null;
        setItem(found);
      })
      .catch(() => undefined);
    return () => controller.abort();
  }, [card, readOnly]);

  if (!card) return (
    <div className="flex min-h-screen items-center justify-center bg-background p-6">
      <p className="text-caption text-muted-foreground">{t("没有可展示的推送卡片", "No push card to show")}</p>
    </div>
  );

  const choices = item?.options ?? [];
  const allow = choices.find((c) => c.action === "allow" || c.action === "allow_always");
  const deny = choices.find((c) => c.action === "deny");
  const status = STATUS[card.status];

  async function answer(choice: Choice, action: "allow" | "deny") {
    if (!item || busy || answered) return;
    setBusy(action);
    setMessage(null);
    const key = newKey();
    const { status, body } = await postApprovalAct(item.session_id, {
      action: choice.action,
      approval_id: item.id,
      choice_id: choice.id,
      key,
    });
    const verdict = actVerdict(status, body);
    if (!mountedRef.current) return;
    setBusy(null);
    if (verdict.ok) setAnswered(true);
    setMessage(verdict.ok ? t("已处理", "Answered") : verdict.stale ? t("决定已过期，请重新打开收件箱", "Decision changed; reopen Inbox") : verdict.error);
  }

  return (
    <div className="flex min-h-screen items-start justify-center bg-background p-4 pt-10 sm:items-center">
      <div className="w-full max-w-md overflow-hidden rounded-card bg-surface shadow-card">
        <header className="flex min-w-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border px-4 py-3">
          <span className={status.className}>
            {status[locale]}
          </span>
          <a
            href={card.link}
            className={cx("shrink-0 rounded text-caption font-medium text-accent-ink underline-offset-2 hover:underline", FOCUS_RING)}
          >
            {t("证据链接", "Evidence")}
          </a>
        </header>
        <div className="space-y-3 px-4 py-4">
          <h1 className="break-words text-body font-semibold text-foreground">{card.title}</h1>
          <p className="tnum text-caption text-muted-foreground">{formatCost(card.cost_micro_usd, locale)}</p>
          {card.status === "needs_decision" && !readOnly && allow && deny ? (
            <div className="flex gap-2 pt-1">
              <button
                type="button"
                disabled={busy !== null || answered}
                onClick={() => answer(allow, "allow")}
                className={cx(
                  "pointer-coarse:h-11 h-9 flex-1 rounded-control bg-primary px-3 text-caption font-semibold text-primary-foreground transition-opacity hover:opacity-90 disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                {t("批准", "Approve")}
              </button>
              <button
                type="button"
                disabled={busy !== null || answered}
                onClick={() => answer(deny, "deny")}
                className={cx(
                  "pointer-coarse:h-11 h-9 flex-1 rounded-control border border-destructive/40 px-3 text-caption font-semibold text-destructive transition-colors hover:bg-fail-tint disabled:opacity-50",
                  FOCUS_RING,
                )}
              >
                {t("拒绝", "Reject")}
              </button>
            </div>
          ) : card.status === "needs_decision" ? (
            <a
              href={card.link}
              className={cx(
                "block rounded-control bg-surface-hover px-3 py-2.5 text-center text-caption font-medium text-foreground transition-colors hover:bg-surface-selected",
                FOCUS_RING,
              )}
            >
              {t("在收件箱中查看", "Review in Inbox")}
            </a>
          ) : null}
          {message && <p className="text-micro text-muted-foreground">{message}</p>}
        </div>
      </div>
    </div>
  );
}
