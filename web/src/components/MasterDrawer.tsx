import { MessageSquareText } from "lucide-react";

import { MasterComposer } from "./fleet/MasterComposer";
import { Drawer, tr, useLocale } from "./ui";

export interface MasterDrawerProps {
  onClose: () => void;
}

/**
 * The one place to message Master (`POST /api/master/message`), opened from
 * the sidebar or the mobile top bar on any view.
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
            {tr(locale, "向主控发消息", "Message Master")}
          </h2>
        </div>
      }
    >
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-4 sm:p-5">
        <MasterComposer autoFocus />
      </div>
    </Drawer>
  );
}
