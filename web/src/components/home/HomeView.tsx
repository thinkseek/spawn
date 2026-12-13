import type { Home } from "../../homeModel";
import { sanitizeLinkError } from "../../linkHealth";
import { ActionRequired } from "./ActionRequired";
import {
  AgentsNowCard,
  ClusterNodesStrip,
  MissionCompletionCard,
  SupervisorCard,
  SystemStatusHero,
} from "./Home";
import { UpgradeNotices } from "./UpgradeNotices";

/**
 * Home, top to bottom, from `GET /api/home` alone: the upgrade outcome and
 * version-skew notices (#623), full-width system health
 * + active diagnostics and cluster node matrix, followed by a 2-column
 * operational cockpit (needs-attention + missions on left, supervisor +
 * working agents on right).
 */
export interface HomeData {
  home: Home;
  /** Home's last read failed (what shows is the last one read). */
  error: string | null;
  readOnly?: boolean;
  onOpenAgent: (session: string) => void;
  onOpenMaster?: () => void;
  onShowMissions: () => void;
  onOpenMission?: (missionId: number) => void;
  onShowAgents: () => void;
  onShowHardware?: (nodeName?: string) => void;
}

export function HomeView({
  home,
  error,
  readOnly = false,
  onOpenAgent,
  onOpenMaster,
  onShowMissions,
  onOpenMission,
  onShowAgents,
  onShowHardware,
}: HomeData) {
  const safeError = sanitizeLinkError(error);
  const openHardware =
    onShowHardware ??
    ((nodeName?: string) => {
      if (typeof window !== "undefined") {
        window.location.hash = nodeName ? `#/hardware?node=${encodeURIComponent(nodeName)}` : "#/hardware";
      }
    });

  return (
    <>
      <UpgradeNotices home={home} />
      <SystemStatusHero
        status={home.system_status}
        cluster={home.cluster}
        alwaysOn={home.always_on}
        agents={home.agents}
        missions={home.missions}
        freshness={home.freshness}
        error={safeError}
        onShowMissions={onShowMissions}
        onShowAgents={onShowAgents}
      />
      <ClusterNodesStrip cluster={home.cluster} onShowHardware={openHardware} />
      <div className="grid grid-cols-1 items-start gap-5 lg:grid-cols-12">
        <div className="flex min-w-0 flex-col gap-5 lg:col-span-7">
          <ActionRequired
            items={home.action_required.items}
            agents={home.agents.items}
            actCount={home.action_required.act_count}
            error={safeError}
            readOnly={readOnly}
            onOpenAgent={onOpenAgent}
          />
          <MissionCompletionCard
            model={home.missions}
            onShowMissions={onShowMissions}
            onOpenMission={onOpenMission}
          />
        </div>
        <div className="flex min-w-0 flex-col gap-5 lg:col-span-5">
          <SupervisorCard supervisor={home.supervisor} onOpenAgent={onOpenAgent} onOpenMaster={onOpenMaster} />
          <AgentsNowCard model={home.agents} onOpenAgent={onOpenAgent} />
        </div>
      </div>
    </>
  );
}
