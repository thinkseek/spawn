import type { ReactNode } from "react";

import type { AgentsNow, MissionProgressSummary, SystemStatusModel } from "../../home";
import { AgentsNowCard, MissionCompletionCard, SystemStatusHero } from "./Home";

/**
 * Home, top to bottom: system status, the one "Action Required" card (only
 * while something waits), the supervisor's fresh lines (only while there
 * are any), mission progress, and who is working now.
 */
export interface HomeData {
  systemStatus: SystemStatusModel;
  missionProgress: MissionProgressSummary;
  actionRequired?: ReactNode;
  notes?: ReactNode;
  agents: AgentsNow;
  onOpenAgent: (session: string) => void;
  onShowMissions: () => void;
  onShowAgents: () => void;
}

export function HomeView(props: HomeData) {
  return (
    <>
      <SystemStatusHero
        status={props.systemStatus}
        missionProgress={props.missionProgress}
        onShowMissions={props.onShowMissions}
        onShowAgents={props.onShowAgents}
      />
      {props.actionRequired}
      {props.notes}
      <MissionCompletionCard model={props.missionProgress} onShowMissions={props.onShowMissions} />
      <AgentsNowCard model={props.agents} onOpenAgent={props.onOpenAgent} />
    </>
  );
}
