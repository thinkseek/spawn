import { useEffect, useRef } from "react";

import { useTypingHold } from "../../composerTypingGuard.ts";
import { focusOf } from "../../keys.ts";
import { triageReducer } from "../../triage.ts";
import type { HomeActionItem } from "../../homeModel.ts";
import { useLocale } from "../ui";

export function ContextDetails({ item, text }: { item: HomeActionItem; text: string }) {
  const s = item.subject;
  return (
    <div className="mt-1 whitespace-pre-wrap break-words text-body text-muted-foreground">
      <p>{text}</p>
      {s.kind === "task_stall" && (
        <p className="mt-1 font-mono text-caption">T{s.task} · {s.task_state} · {s.job} · {s.job_state}</p>
      )}
      {s.kind === "task_recovery" && (
        <p className="mt-1 font-mono text-caption">{s.phase_kind}</p>
      )}
    </div>
  );
}

export function useInboxNav(
  queue: readonly HomeActionItem[],
  selected: HomeActionItem | null,
  pick: (item: HomeActionItem) => void,
  snooze: () => void,
) {
  const listRef = useRef<HTMLUListElement>(null);
  const dockRef = useRef<HTMLDivElement>(null);
  const held = useTypingHold(queue.map((i) => i.key));
  useEffect(() => {
    if (!selected) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.repeat || event.isComposing || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
      const active = document.activeElement;
      const focus = focusOf(active);
      if (focus.modal || focus.armed || (focus.inText && event.key !== "Escape")) return;
      const intent = triageReducer(queue.indexOf(selected), queue.length, event.key);
      if (!intent) return;
      if (intent.kind === "blur") {
        if (active instanceof HTMLElement) active.blur();
      } else if (intent.kind === "move") {
        pick(queue[intent.index]);
        listRef.current?.children[intent.index]?.scrollIntoView({ block: "nearest" });
      } else if (!held().has(selected.key)) {
        if (intent.kind === "snooze") snooze();
        else {
          const dock = dockRef.current;
          dock?.querySelector<HTMLButtonElement>(`[data-choice-index="${intent.index}"]`)?.click();
          dock?.querySelector("textarea")?.focus();
        }
      }
      event.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [queue, selected, pick, snooze, held]);
  return { listRef, dockRef };
}

export function InboxKeyHint() {
  const { t } = useLocale();
  return (
    <p data-triage-hint className="text-micro text-faint-foreground">
      {t("j/k 移动 · 1-9 选择 · e 延后", "j/k move · 1-9 choose · e snooze")}
    </p>
  );
}
