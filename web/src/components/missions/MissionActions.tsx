/* The two actions a mission's state asks of the owner, shared by Home's
 * Action Required card and the Missions page: resume a halted mission from
 * the page (`POST /api/missions/<id>/resume`), or copy the one CLI command
 * the page cannot run itself. */

import { Copy, MessageSquareText, PauseCircle, Play } from "lucide-react";
import { useState } from "react";

import { appStore } from "../../appStore";
import { postPause, postResume } from "../../api";
import { copyText } from "../../clipboard";
import { newKey } from "../../input";
import { openMasterWithContext } from "../../masterContext";
import { pollStoreKey } from "../../storePoll";
import { Button } from "../aui/kit";
import { tr, useLocale } from "../ui";

/** Re-read the missions board immediately after a write or retry. */
export function refreshMissions(): void {
  try {
    void appStore.refresh(pollStoreKey("missions"), { fresh: true }).catch(() => undefined);
  } catch {
    // Standalone render/tests without a mounted poll entry.
  }
}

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

/** What a pause from the page came to. */
type Paused =
  | { state: "idle" }
  | { state: "sending" }
  | { state: "done" }
  | { state: "refused"; why: string };

/** A pause's Pause button (`POST /api/missions/<id>/pause`, objective 099):
 * it holds an open mission and the page reads it back. */
export function PauseButton({
  mission,
  onPaused,
}: {
  mission: number;
  onPaused?: () => void;
}) {
  const { locale } = useLocale();
  const [key] = useState(() => newKey());
  const [paused, setPaused] = useState<Paused>({ state: "idle" });
  const unreachable = tr(locale, "无法连接服务端", "Server not reachable");
  const send = () => {
    setPaused({ state: "sending" });
    void postPause(mission, key).then(
      ({ status, body }) => {
        if (status === 202) {
          setPaused({ state: "done" });
          onPaused?.();
          return;
        }
        const error = (body as { error?: unknown } | null)?.error;
        setPaused({
          state: "refused",
          why: typeof error === "string" ? error : status === null ? unreachable : `HTTP ${status}`,
        });
      },
      () => setPaused({ state: "refused", why: unreachable }),
    );
  };
  return (
    <span className="inline-flex min-w-0 items-center gap-1.5">
      {paused.state === "refused" && (
        <span className="max-w-64 truncate text-micro text-destructive" title={paused.why}>
          {paused.why}
        </span>
      )}
      <Button
        variant="secondary"
        size="sm"
        onClick={send}
        disabled={paused.state === "sending" || paused.state === "done"}
        loading={paused.state === "sending"}
        title={tr(locale, `暂停任务 #${mission}`, `Pause mission #${mission}`)}
        icon={<PauseCircle size={12} aria-hidden="true" />}
      >
        {paused.state === "sending"
          ? tr(locale, "暂停中…", "Pausing")
          : paused.state === "done"
            ? tr(locale, "已暂停", "Paused")
            : tr(locale, "暂停", "Pause")}
      </Button>
    </span>
  );
}

/** Ask Master about a mission, with the mission as the message's page
 * anchor (masterContext.ts). */
export function MissionAskMasterButton({
  mission,
  title,
}: {
  mission: number;
  title: string;
}) {
  const { locale } = useLocale();
  return (
    <Button
      variant="ghost"
      size="sm"
      onClick={() => openMasterWithContext({ kind: "mission", id: mission, title })}
      title={tr(locale, "带着这个任务的上下文问主控", "Ask Master about this mission")}
      icon={<MessageSquareText size={12} aria-hidden="true" />}
    >
      {tr(locale, "问主控", "Ask Master")}
    </Button>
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
          void copyText(command).then((ok) => {
            setCopied(ok);
            if (ok) window.setTimeout(() => setCopied(false), 1_500);
          });
        }}
        title={tr(locale, "复制命令", "Copy command")}
        icon={<Copy size={11} aria-hidden="true" />}
      >
        {copied ? tr(locale, "已复制", "Copied") : tr(locale, "复制", "Copy")}
      </Button>
    </span>
  );
}
