import { MessageSquareText, PauseCircle, Play, RefreshCw } from "lucide-react";
import { useState, type ReactNode } from "react";

import { appStore } from "../../appStore";
import { postMaster, postPause, postResume } from "../../api";
import { masterBody, masterVerdict } from "../../master";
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
  variant?: "primary" | "ghost";
  icon: ReactNode;
  labels: { idle: string; sending: string; done: string };
  onDone?: () => void;
  onBusy?: (busy: boolean) => void;
}) {
  const { t } = useLocale();
  const [key] = useState(() => newKey());
  const [op, setOp] = useState<OpState>({ state: "idle" });
  const unreachable = t("无法连接服务端", "Server not reachable");
  const send = () => {
    setOp({ state: "sending" });
    p.onBusy?.(true);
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
    ).finally(() => p.onBusy?.(false));
  };
  return (
    <span className="inline-flex max-w-full shrink-0 items-center gap-1.5">
      {op.state === "refused" && (
        <span className="max-w-64 truncate text-micro text-destructive" title={op.why}>
          {op.why}
        </span>
      )}
      <Button
        variant={p.variant ?? "secondary"}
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

export function ResumeButton({ resume, onDone, onBusy }: {
  resume: { mission: number; halt: number };
  onDone?: () => void;
  onBusy?: (busy: boolean) => void;
}) {
  const { t } = useLocale();
  return (
    <MissionOpButton
      variant="primary"
      onDone={onDone}
      onBusy={onBusy}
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

export function MissionDecisions({ resume, refresh }: {
  resume: { mission: number; halt: number };
  refresh: () => void;
}) {
  const { t } = useLocale();
  const [busy, setBusy] = useState(false);
  const [resolved, setResolved] = useState(false);
  const { mission, halt } = resume;
  const done = () => {
    setResolved(true);
    refresh();
    refreshMissions();
  };
  const pause = t("暂停并搁置", "Pause and defer");
  const ask = t("交主控排查", "Ask supervisor");
  return (
    <fieldset disabled={busy || resolved} className="flex min-w-0 flex-wrap items-center gap-2">
      <ResumeButton resume={resume} onBusy={setBusy} onDone={done} />
      <MissionOpButton
        title={pause} icon={<PauseCircle size={13} />}
        labels={{ idle: pause, sending: t("暂停中…", "Pausing…"), done: t("已暂停", "Paused") }}
        run={(key) => postPause(mission, key, "Paused from Inbox")}
        onBusy={setBusy} onDone={done}
      />
      <MissionOpButton
        variant="ghost" title={ask} icon={<MessageSquareText size={13} />}
        labels={{ idle: ask, sending: t("发送中…", "Sending…"), done: t("已交主控排查", "Sent to supervisor") }}
        onBusy={setBusy}
        run={async (key) => {
          const message = t(
            `请排查项目 #${mission} 的阻断事件 #${halt}，说明原因并建议下一步，先不要恢复运行。`,
            `Diagnose halt #${halt} on mission #${mission} and propose next steps. Leave it halted for review.`,
          );
          const reply = await postMaster(masterBody(message, "auto", key, { kind: "mission", id: mission }));
          const result = masterVerdict(reply.status, reply.body);
          return result.state === "sent" ? reply : { status: null, body: { error: result.error } };
        }}
      />
    </fieldset>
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
      <code title={command} className="min-w-0 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground select-all">
        {command}
      </code>
      <CopyTextButton locale={locale} text={command} label={t("复制", "Copy")} />
    </span>
  );
}
