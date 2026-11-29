import type { ReactNode } from "react";

import type { PollResult } from "../../api";
import type { Approvals } from "../../approvals";
import type { AgentsNow, MissionProgressSummary, NeedItem, SystemStatusModel } from "../../home";
import { ActionRequired } from "./ActionRequired";
import { AgentsNowCard, MissionCompletionCard, SystemStatusHero } from "./Home";

/**
 * Home, top to bottom: system status, the one "Action Required" card (only
 * while something waits), the supervisor's fresh lines (only while there
 * are any), mission progress, and who is working now.
 */
export interface HomeData {
  systemStatus: SystemStatusModel;
  missionProgress: MissionProgressSummary;
  actionableNeeds: NeedItem[];
  approvals: PollResult<Approvals>;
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
      <ActionRequired needs={props.actionableNeeds} approvals={props.approvals} onOpenAgent={props.onOpenAgent} />
      {props.notes}
      <MissionCompletionCard model={props.missionProgress} onShowMissions={props.onShowMissions} />
      <AgentsNowCard model={props.agents} onOpenAgent={props.onOpenAgent} />
    </>
  );
}
