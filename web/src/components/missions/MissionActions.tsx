import { MessageSquareText, PauseCircle, Play, RefreshCw } from "lucide-react";
import { useState, type ReactNode } from "react";

import { appStore } from "../../appStore";
import { postPause, postResume } from "../../api";
import { newKey } from "../../input";
import { openMasterWithContext } from "../../masterContext";
import type { Mission } from "../../missions";
import { handleHashLinkClick } from "../../navigation";
import { missionClass, missionName } from "../../ordering";
import { pollStoreKey } from "../../storePoll";
import { Button } from "../aui/kit";
import { BTN_PRIMARY, BTN_SUBTLE, CopyTextButton, FOCUS_RING, cx, useLocale } from "../ui";

export function refreshMissions(): void {
  try {
    void appStore.refresh(pollStoreKey("missions"), { fresh: true }).catch(() => undefined);
  } catch {
    // Standalone render/tests without a mounted poll entry.
  }
}

type OpState = { state: "idle" | "sending" | "done" } | { state: "refused"; why: string };

function MissionOpButton(p: {
  run: (key: string) => Promise<{ status: number | null; body: unknown }>;
  title: string;
  icon: ReactNode;
  labels: { idle: string; sending: string; done: string };
  onDone?: () => void;
}) {
  const { t } = useLocale();
  const [key] = useState(() => newKey());
  const [op, setOp] = useState<OpState>({ state: "idle" });
  const unreachable = t("无法连接服务端", "Server not reachable");
  const send = () => {
    setOp({ state: "sending" });
    void p.run(key).then(
      ({ status, body }) => {
        if (status === 202) {
          setOp({ state: "done" });
          p.onDone?.();
          return;
        }
        const error = (body as { error?: unknown } | null)?.error;
        setOp({
          state: "refused",
          why: typeof error === "string" ? error : status === null ? unreachable : `HTTP ${status}`,
        });
      },
      () => setOp({ state: "refused", why: unreachable }),
    );
  };
  return (
    <span className="inline-flex min-w-0 items-center gap-1.5">
      {op.state === "refused" && (
        <span className="max-w-64 truncate text-micro text-destructive" title={op.why}>
          {op.why}
        </span>
      )}
      <Button
        variant="secondary"
        size="sm"
        onClick={send}
        disabled={op.state === "sending" || op.state === "done"}
        loading={op.state === "sending"}
        title={p.title}
        icon={p.icon}
      >
        {op.state === "sending" ? p.labels.sending : op.state === "done" ? p.labels.done : p.labels.idle}
      </Button>
    </span>
  );
}

export function ResumeButton({ resume }: { resume: { mission: number; halt: number } }) {
  const { t } = useLocale();
  return (
    <MissionOpButton
      run={(key) => postResume(resume.mission, { halt: resume.halt, key })}
      title={t(`恢复任务 #${resume.mission}`, `Resume mission #${resume.mission}`)}
      icon={<Play size={12} aria-hidden="true" />}
      labels={{
        idle: t("恢复运行", "Resume"),
        sending: t("恢复中…", "Resuming"),
        done: t("已恢复", "Resumed"),
      }}
    />
  );
}

export function PauseButton({ mission, onPaused }: { mission: number; onPaused?: () => void }) {
  const { t } = useLocale();
  return (
    <MissionOpButton
      run={(key) => postPause(mission, key)}
      title={t(`暂停任务 #${mission}`, `Pause mission #${mission}`)}
      icon={<PauseCircle size={12} aria-hidden="true" />}
      labels={{
        idle: t("暂停", "Pause"),
        sending: t("暂停中…", "Pausing"),
        done: t("已暂停", "Paused"),
      }}
      onDone={onPaused}
    />
  );
}

export function MissionAskMasterButton({ mission, title }: { mission: number; title: string }) {
  const { t } = useLocale();
  return (
    <Button
      variant="ghost"
      size="sm"
      onClick={() => openMasterWithContext({ kind: "mission", id: mission, title })}
      title={t("带着这个任务的上下文问主控", "Ask Master about this mission")}
      icon={<MessageSquareText size={12} aria-hidden="true" />}
    >
      {t("问主控", "Ask Master")}
    </Button>
  );
}

export function MissionQuickActions(p: { mission: Mission; readOnly: boolean }) {
  if (p.readOnly || p.mission.id === null) return null;
  return (
    <>
      {p.mission.halt && (
        <ResumeButton
          key={`${p.mission.id}:${p.mission.halt.event}`}
          resume={{ mission: p.mission.id, halt: p.mission.halt.event }}
        />
      )}
      {!p.mission.halted && !p.mission.paused && missionClass(p.mission) !== "closed" && (
        <PauseButton mission={p.mission.id} onPaused={refreshMissions} />
      )}
      <MissionAskMasterButton mission={p.mission.id} title={missionName(p.mission)} />
    </>
  );
}

export function MissionRetryButtons(p: { onNavigateHash?: (hash: string) => void; homeLabel: string }) {
  const { t } = useLocale();
  return (
    <div className="flex flex-wrap justify-center gap-2">
      <button type="button" onClick={refreshMissions} className={cx(BTN_PRIMARY, "h-8", FOCUS_RING)}>
        <RefreshCw size={12} aria-hidden="true" />
        {t("重新加载", "Retry")}
      </button>
      <a
        href="#/fleet"
        onClick={(e) => handleHashLinkClick(e, "#/fleet", p.onNavigateHash)}
        className={cx(BTN_SUBTLE, "h-8 bg-inset px-3 text-foreground", FOCUS_RING)}
      >
        {p.homeLabel}
      </a>
    </div>
  );
}

export function CopyCommand({ command }: { command: string }) {
  const { locale, t } = useLocale();
  return (
    <span className="inline-flex min-w-0 max-w-full items-center gap-1.5">
      <code className="min-w-0 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground select-all">
        {command}
      </code>
      <CopyTextButton locale={locale} text={command} label={t("复制", "Copy")} />
    </span>
  );
}
