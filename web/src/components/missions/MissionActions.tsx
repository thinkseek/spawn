/* The two actions a mission's state asks of the owner, shared by Home's
 * Action Required card and the Missions page: resume a halted mission from
 * the page (`POST /api/missions/<id>/resume`), or copy the one CLI command
 * the page cannot run itself. */

import { Copy, Play } from "lucide-react";
import { useState } from "react";

import { postResume } from "../../api";
import { newKey } from "../../input";
import { Button } from "../aui/kit";
import { tr, useLocale } from "../ui";

/** What a resume from the page came to. */
type Resumed = { state: "idle" } | { state: "sending" } | { state: "done" } | { state: "refused"; why: string };

/** A halted mission's Resume button with idempotency key per halt. */
export function ResumeButton({ resume }: { resume: { mission: number; halt: number } }) {
  const { locale } = useLocale();
  const [key] = useState(() => newKey());
  const [resumed, setResumed] = useState<Resumed>({ state: "idle" });
  const unreachable = tr(locale, "无法连接服务端", "Server not reachable");
  const send = () => {
    setResumed({ state: "sending" });
    void postResume(resume.mission, { halt: resume.halt, key }).then(
      ({ status, body }) => {
        if (status === 202) {
          setResumed({ state: "done" });
          return;
        }
        const error = (body as { error?: unknown } | null)?.error;
        setResumed({
          state: "refused",
          why: typeof error === "string" ? error : status === null ? unreachable : `HTTP ${status}`,
        });
      },
      () => setResumed({ state: "refused", why: unreachable }),
    );
  };
  return (
    <span className="inline-flex min-w-0 items-center gap-1.5">
      {resumed.state === "refused" && (
        <span className="max-w-64 truncate text-micro text-destructive" title={resumed.why}>
          {resumed.why}
        </span>
      )}
      <Button
        variant="secondary"
        size="sm"
        onClick={send}
        disabled={resumed.state === "sending" || resumed.state === "done"}
        loading={resumed.state === "sending"}
        title={tr(locale, `恢复任务 #${resume.mission}`, `Resume mission #${resume.mission}`)}
        icon={<Play size={12} aria-hidden="true" />}
      >
        {resumed.state === "sending"
          ? tr(locale, "恢复中…", "Resuming")
          : resumed.state === "done"
            ? tr(locale, "已恢复", "Resumed")
            : tr(locale, "恢复运行", "Resume")}
      </Button>
    </span>
  );
}

/** A CLI command to copy, for an item the page cannot act on itself. */
export function CopyCommand({ command }: { command: string }) {
  const { locale } = useLocale();
  const [copied, setCopied] = useState(false);
  return (
    <span className="inline-flex min-w-0 max-w-full items-center gap-1.5">
      <code className="min-w-0 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground select-all">
        {command}
      </code>
      <Button
        variant="ghost"
        size="sm"
        onClick={() => {
          void navigator.clipboard?.writeText(command).then(
            () => {
              setCopied(true);
              window.setTimeout(() => setCopied(false), 1_500);
            },
            () => setCopied(false),
          );
        }}
        title={tr(locale, "复制命令", "Copy command")}
        icon={<Copy size={11} aria-hidden="true" />}
      >
        {copied ? tr(locale, "已复制", "Copied") : tr(locale, "复制", "Copy")}
      </Button>
    </span>
  );
}
