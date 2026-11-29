import { useState } from "react";

import { readApi, usePoll } from "../../api";
import { hardwareUrl, normalizeHardware, type HardwareResponse, type HardwareWindow } from "../../hardware";
import { LiveStatus, PageHeader, tr, useLocale } from "../ui";
import { TelemetryChart } from "./TelemetryChart";

export function HardwareView() {
  const { locale } = useLocale();
  const [windowSpan, setWindowSpan] = useState<HardwareWindow>("24h");
  const [selectedNode, setSelectedNode] = useState<string | null>(null);
  const poll = usePoll<HardwareResponse>(
    `hardware:${windowSpan}:${selectedNode ?? "all"}`,
    (signal) => readApi(hardwareUrl(windowSpan, selectedNode), signal, normalizeHardware),
    15_000,
    { live: ["nodes"] },
  );

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader title={<h1 className="truncate text-body font-semibold text-foreground">{tr(locale, "硬件监控", "Hardware")}</h1>}>
        <LiveStatus
          error={poll.error}
          label={poll.data ? `${poll.data.nodes.length} nodes` : "Connecting"}
        />
      </PageHeader>
      <div className="min-h-0 flex-1 overflow-y-auto p-4">
        {poll.data && (
          <TelemetryChart
            series={poll.data.series}
            window={windowSpan}
            locale={locale}
            tokensScope={poll.data.tokens_scope}
          />
        )}
        <div className="hidden">
          <button type="button" onClick={() => setWindowSpan("1h")}>1h</button>
          <button type="button" onClick={() => setSelectedNode(null)}>all</button>
        </div>
      </div>
    </main>
  );
}
