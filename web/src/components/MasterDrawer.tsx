import { MessageSquareText } from "lucide-react";

import { MasterComposer } from "./fleet/MasterComposer";
import { Drawer, tr, useLocale } from "./ui";

export interface MasterDrawerProps {
  onClose: () => void;
}

/**
 * Global slide-over drawer letting operators send messages directly to Master Control
 * (`POST /api/master/message`) from any dashboard view, desktop or mobile.
 */
export function MasterDrawer({ onClose }: MasterDrawerProps) {
  const { locale } = useLocale();

  return (
    <Drawer
      onClose={onClose}
      width="max-w-xl"
      header={
        <div className="flex min-w-0 items-center gap-2.5">
          <span className="grid size-7 shrink-0 place-items-center rounded-control bg-inset text-foreground shadow-hairline">
            <MessageSquareText size={15} />
          </span>
          <h2 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "向主控发消息 (Master Control)", "Message Master Control")}
          </h2>
        </div>
      }
    >
      <div className="min-h-0 flex-1 space-y-4 overflow-y-auto overscroll-contain p-4 sm:p-5">
        <MasterComposer autoFocus />

        <div className="rounded-card bg-surface p-3.5 text-caption leading-relaxed text-muted-foreground shadow-card">
          <p>
            {tr(
              locale,
              "• 消息通过 POST /api/master/message 直达主控：主控处于停止状态时会自动先唤醒再投递。",
              "• Messages route to POST /api/master/message and automatically wake a stopped supervisor before delivery.",
            )}
          </p>
          <p className="mt-1">
            {tr(
              locale,
              "• 发送前先落盘到本地 IndexedDB 发件箱并附带幂等键，网络抖动或切屏重连后会自动重试且不会重复输入。",
              "• Every prompt is staged in your IndexedDB outbox with an idempotency key so reconnects never lose or duplicate messages.",
            )}
          </p>
          <p className="mt-1">
            {tr(
              locale,
              "• 模式说明：auto（智能选择）/ steer（正在运行时立刻插话）/ queue（排队等待下一回合）/ restart（重启主控并执行）。",
              "• Modes: auto (smart default), steer (interrupt running turn), queue (next turn), restart (restart supervisor session).",
            )}
          </p>
        </div>
      </div>
    </Drawer>
  );
}
