import { useEffect, useState } from "react";

import { fetchTaskTexts, type MissionTask, type TaskTexts } from "../../missions";
import { formatBytes, isCut } from "../../validated";
import { cx, useLocale } from "../ui";
import { Markdown } from "./Markdown";

export function hasCutText(task: MissionTask): boolean {
  return (
    isCut(task.brief, task.brief_bytes ?? null) ||
    isCut(task.report, task.report_bytes ?? null) ||
    isCut(task.review_note, task.review_note_bytes ?? null)
  );
}

export interface TaskTextsRead {
  texts: TaskTexts | null;
  error: string | null;
  loading: boolean;
  want: () => void;
}

export function useTaskTexts(task: MissionTask, opened: boolean): TaskTextsRead {
  const [texts, setTexts] = useState<TaskTexts | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [asked, setAsked] = useState(0);
  const id = task.id;
  const cut = hasCutText(task);
  const wanted = opened || asked > 0;
  useEffect(() => {
    if (!wanted || id === null || !cut) return;
    const controller = new AbortController();
    setLoading(true);
    fetchTaskTexts(id, controller.signal)
      .then((read) => {
        setTexts(read);
        setError(null);
      })
      .catch((cause: unknown) => {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        setError(cause instanceof Error ? cause.message : "request failed");
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [id, wanted, cut, task.updated_at_ms, asked]);
  const held = texts?.id === id ? texts : null;
  return {
    texts: held,
    error,
    loading,
    want: () => {
      if (held === null && !loading) setAsked((c) => c + 1);
    },
  };
}

const WHAT_ZH: Record<string, string> = {
  report: "交付报告",
  brief: "任务说明",
  note: "评审意见",
};

export function TaskText({
  what,
  excerpt,
  bytes,
  full,
  read,
  className,
}: {
  what: string;
  excerpt: string | null;
  bytes: number | null | undefined;
  full: string | null | undefined;
  read: TaskTextsRead;
  className?: string;
}) {
  const { t } = useLocale();
  const whatZh = WHAT_ZH[what] ?? what;
  const whole = read.texts !== null ? (full ?? null) : null;
  const shown = whole ?? excerpt;
  const more = whole === null && isCut(excerpt, bytes ?? null);
  return (
    <>
      {shown && <Markdown source={shown} className={className} />}
      {more && (
        <p className={cx("text-caption", shown && "mt-1")}>
          {read.error && (
            <span className="text-destructive">
              {t(`无法读取${whatZh}：${read.error}`, `Could not read the ${what}: ${read.error}`)}{" "}
            </span>
          )}
          {read.loading ? (
            <span className="text-faint-foreground">
              {t(`正在读取${whatZh}…`, `Reading the ${what}…`)}
            </span>
          ) : (
            <button type="button" onClick={read.want} className="rounded text-info hover:underline">
              {shown
                ? t(`展开完整${whatZh}`, `Show the whole ${what}`)
                : t(`查看${whatZh}`, `Show the ${what}`)}{" "}
              ({formatBytes(bytes ?? 0)})
            </button>
          )}
        </p>
      )}
    </>
  );
}
