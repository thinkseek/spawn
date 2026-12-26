import { Check, HelpCircle, ShieldAlert, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { T3ApprovalOption, T3PendingRequest, T3ThreadProjection, T3UserInputQuestion } from "../../agent-runtime/validators.ts";
import { tr, type Locale } from "../../i18n.ts";
import { FOCUS_RING, cx } from "../ui";
import { Badge } from "../ui/badge";

type RespondFn = (payload: {
  request_id: string;
  decision?: string;
  feedback?: string;
  answers?: Record<string, string>;
}) => Promise<string | null>;

const DEFAULT_APPROVALS: T3ApprovalOption[] = [
  { decision: "accept", label: "允许一次 / Allow" },
  { decision: "acceptForSession", label: "本会话允许 / Session" },
  { decision: "decline", label: "拒绝 / Decline" },
];

export function T3TimelineView({ projection, locale }: { projection: T3ThreadProjection; locale: Locale }) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const lastLen = projection.messages[projection.messages.length - 1]?.text.length ?? 0;
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 140 || el.scrollTop === 0) el.scrollTop = el.scrollHeight;
  }, [projection.messages.length, lastLen]);

  return (
    <div ref={scrollRef} data-testid="t3-thread-timeline" className="absolute inset-0 overflow-y-auto px-3 py-3 sm:px-5 sm:py-4">
      <div className="mx-auto flex max-w-3xl flex-col gap-3">
        {(projection.model || projection.status) && (
          <div className="flex flex-wrap items-center gap-2 text-micro text-muted-foreground">
            {projection.model && <span className="rounded bg-white/[0.06] px-1.5 py-0.5 font-mono text-[11px] ring-1 ring-inset ring-white/10">{projection.model}</span>}
            {projection.status && <span>{projection.status}</span>}
          </div>
        )}
        {projection.error && (
          <div className="rounded-lg border border-destructive/40 bg-destructive/15 px-3 py-2 text-caption text-destructive">{projection.error}</div>
        )}
        {projection.messages.length === 0 ? (
          <p className="py-8 text-center text-caption text-muted-foreground">{tr(locale, "暂无对话记录，可在下方直接发送指令。", "No messages yet. Send a message below.")}</p>
        ) : (
          projection.messages.map((m, idx) => (
            <article
              key={m.id ?? `${m.role}-${idx}`}
              data-t3-role={m.role}
              className={cx(
                "rounded-xl border px-3.5 py-2.5 text-[13px] leading-relaxed",
                m.role === "user"
                  ? "ml-6 border-info/30 bg-info-tint/25 text-foreground sm:ml-12"
                  : m.role === "system"
                    ? "border-warning/30 bg-warning/10 text-muted-foreground"
                    : "border-white/10 bg-white/[0.03] text-foreground",
              )}
            >
              <div className="mb-1 flex items-center gap-2 text-[11px] font-medium text-muted-foreground">
                <span>{m.role === "user" ? tr(locale, "用户", "User") : m.role === "system" ? tr(locale, "系统", "System") : tr(locale, "助手", "Assistant")}</span>
                {m.streaming && <Badge tone="info" dot live size="sm">{tr(locale, "输出中", "Streaming")}</Badge>}
              </div>
              <div className="whitespace-pre-wrap break-words font-sans">{m.text}</div>
            </article>
          ))
        )}
      </div>
    </div>
  );
}

function QuestionBlock({ question, value, onChange, locale }: { question: T3UserInputQuestion; value: string; onChange: (next: string) => void; locale: Locale }) {
  const selected = new Set(question.multi_select ? value.split("\n").map((s) => s.trim()).filter(Boolean) : value ? [value] : []);
  const toggle = (v: string) => {
    if (!question.multi_select) return onChange(v);
    const next = new Set(selected);
    if (next.has(v)) next.delete(v); else next.add(v);
    onChange(Array.from(next).join("\n"));
  };
  return (
    <div className="space-y-1.5">
      <div className="text-caption font-medium text-foreground">
        {question.header ? <span className="mr-1.5 text-info">[{question.header}]</span> : null}
        <span>{question.question}</span>
      </div>
      {question.options.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {question.options.map((opt, idx) => {
            const v = opt.value || opt.label;
            return (
              <button
                key={`${question.id}-${idx}`}
                type="button"
                onClick={() => toggle(v)}
                title={opt.description}
                className={cx(
                  "min-h-9 rounded-md border px-2.5 py-1.5 text-left text-caption transition-colors pointer-coarse:min-h-11",
                  selected.has(v) ? "border-info bg-info-tint text-foreground" : "border-white/15 bg-white/[0.04] text-muted-foreground hover:bg-white/[0.1] hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <span className="font-medium">{opt.label}</span>
                {opt.description && <span className="ml-1.5 text-[11px] opacity-75">{opt.description}</span>}
              </button>
            );
          })}
        </div>
      )}
      {(question.allow_custom_answer || question.options.length === 0) && (
        <input
          type="text"
          value={value}
          onChange={(e) => onChange(e.target.value)}
          placeholder={tr(locale, "输入自定义回答…", "Type a custom answer…")}
          className={cx("h-9 w-full rounded-md border border-white/15 bg-black/40 px-2.5 text-caption text-foreground placeholder:text-faint-foreground", FOCUS_RING)}
        />
      )}
    </div>
  );
}

function PendingRequestCard({ req, locale, onRespond }: { req: T3PendingRequest; locale: Locale; onRespond: RespondFn }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [feedback, setFeedback] = useState("");
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const isUserInput = req.kind === "user_input" || req.questions.length > 0;
  const options = req.options.length > 0 ? req.options : DEFAULT_APPROVALS;

  const submit = async (payload: { decision?: string; feedback?: string; answers?: Record<string, string> }) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    const err = await onRespond({ request_id: req.id, ...payload });
    setBusy(false);
    if (err) setError(err);
  };

  return (
    <div data-testid="t3-pending-request" data-request-id={req.id} className="rounded-lg border border-warning/40 bg-warning/10 p-3 text-caption">
      <div className="mb-2 flex items-center gap-2">
        {isUserInput ? <HelpCircle size={14} className="shrink-0 text-info" aria-hidden="true" /> : <ShieldAlert size={14} className="shrink-0 text-warning" aria-hidden="true" />}
        <Badge tone={isUserInput ? "info" : "warning"} size="sm">
          {isUserInput ? tr(locale, "待回答", "Question") : tr(locale, `待审批 · ${req.kind}`, `Approval · ${req.kind}`)}
        </Badge>
        {req.reason && <span className="truncate text-[11px] text-muted-foreground">{req.reason}</span>}
      </div>
      {req.prompt && <p className="mb-2 whitespace-pre-wrap break-words font-mono text-[12px] text-foreground">{req.prompt}</p>}
      {isUserInput ? (
        <div className="space-y-2.5">
          {req.questions.map((q) => (
            <QuestionBlock key={q.id} question={q} value={answers[q.id] ?? ""} onChange={(val) => setAnswers((prev) => ({ ...prev, [q.id]: val }))} locale={locale} />
          ))}
          <div className="flex flex-wrap items-center gap-2 pt-1">
            <button
              type="button"
              data-testid="t3-request-submit"
              disabled={busy || Object.values(answers).every((v) => !v.trim())}
              onClick={() => void submit({ answers })}
              className={cx("inline-flex min-h-9 items-center gap-1.5 rounded-md bg-primary px-3 text-caption font-medium text-primary-foreground hover:opacity-90 disabled:opacity-40 pointer-coarse:min-h-11", FOCUS_RING)}
            >
              <Check size={13} aria-hidden="true" />
              <span>{tr(locale, "提交回答", "Submit")}</span>
            </button>
            <button
              type="button"
              data-testid="t3-request-dismiss"
              disabled={busy}
              onClick={() => void submit({ decision: "dismiss" })}
              className={cx("inline-flex min-h-9 items-center gap-1 rounded-md border border-white/15 bg-white/[0.05] px-2.5 text-caption text-muted-foreground hover:bg-white/[0.1] disabled:opacity-40 pointer-coarse:min-h-11", FOCUS_RING)}
            >
              <X size={12} aria-hidden="true" />
              <span>{tr(locale, "忽略", "Dismiss")}</span>
            </button>
          </div>
        </div>
      ) : (
        <div className="space-y-2">
          <input
            type="text"
            value={feedback}
            disabled={busy}
            onChange={(e) => setFeedback(e.target.value)}
            placeholder={tr(locale, "可选补充说明…", "Optional feedback…")}
            className={cx("h-8 w-full rounded-md border border-white/15 bg-black/35 px-2.5 text-caption text-foreground placeholder:text-faint-foreground", FOCUS_RING)}
          />
          <div className="flex flex-wrap gap-2">
            {options.map((opt) => {
              const isDecline = opt.decision === "decline" || opt.decision === "cancel";
              return (
                <button
                  key={opt.decision}
                  type="button"
                  data-testid={`t3-decision-${opt.decision}`}
                  disabled={busy}
                  title={opt.warning}
                  onClick={() => void submit({ decision: opt.decision, ...(feedback.trim() ? { feedback: feedback.trim() } : {}) })}
                  className={cx(
                    "inline-flex min-h-9 items-center gap-1.5 rounded-md border px-3 text-caption font-medium transition-colors disabled:opacity-40 pointer-coarse:min-h-11",
                    isDecline
                      ? "border-destructive/40 bg-destructive/15 text-destructive hover:bg-destructive/25"
                      : opt.decision === "accept"
                        ? "border-primary bg-primary text-primary-foreground hover:opacity-90"
                        : "border-white/20 bg-white/[0.08] text-foreground hover:bg-white/[0.15]",
                    FOCUS_RING,
                  )}
                >
                  <span>{opt.label}</span>
                </button>
              );
            })}
          </div>
        </div>
      )}
      {error && <p className="mt-1.5 text-micro text-destructive">{error}</p>}
    </div>
  );
}

export function T3PendingRequestsBar({ requests, locale, onRespond }: { requests: T3PendingRequest[]; locale: Locale; onRespond: RespondFn }) {
  if (requests.length === 0) return null;
  return (
    <div data-testid="t3-pending-requests" className="max-h-72 shrink-0 space-y-2 overflow-y-auto border-t border-warning/30 bg-black/45 px-3 py-2.5 sm:px-4">
      {requests.map((req) => <PendingRequestCard key={req.id} req={req} locale={locale} onRespond={onRespond} />)}
    </div>
  );
}
