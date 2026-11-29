import type { ReactNode } from "react";

import type {
  AgentsNow,
  Digest,
  MissionProgressSummary,
  NeedItem,
  SystemStatusModel,
} from "../../home";
import type { AgentCadenceInfo, BoundaryKind, TrustMode } from "../../triage";
import {
  AgentsNowCard,
  MissionCompletionCard,
  NeedsYou,
  SystemStatusHero,
} from "./Home";

/**
 * Calm Pull-first Home canvas:
 *   1. Stable SystemStatusHero (Trust Dial + inline Catch-up + Copy Brief + Push Inbox entry)
 *   2. Optional slim 1-line InterruptStrip when hard Push blockers require immediate judgment
 *   3. MissionCompletionCard (primary Pull centerpiece)
 *   4. AgentsNowCard (live execution + silent stall cadence)
 *   5. MasterComposer (human intent command input)
 */
export interface HomeData {
  now: number;
  systemStatus: SystemStatusModel;
  missionProgress: MissionProgressSummary;
  freshnessLevel: "fresh" | "aging" | "frozen";
  freshnessLabel: string;
  actionableNeeds: NeedItem[];
  interruptBanner?: ReactNode;
  trustMode?: TrustMode;
  onTrustModeChange?: (mode: TrustMode) => void;
  digest?: Digest | null;
  awayAtMs?: number | null;
  briefText?: string | null;
  triageSummary?: {
    totalCount: number;
    interruptCount: number;
    absorbedCount: number;
  };
  onOpenInbox?: (boundary?: BoundaryKind) => void;
  agentCadenceById?: ReadonlyMap<string, AgentCadenceInfo>;
  approvals?: ReactNode;
  masterControl?: ReactNode;
  agents: AgentsNow;
  onOpenAgent: (session: string) => void;
  onShowNodes?: () => void;
  onShowMissions: () => void;
  onShowAgents: () => void;
  onShowFeatures: () => void;
}

export function HomeView(props: HomeData) {
  const managedPush = Boolean(props.onOpenInbox);
  return (
    <>
      <SystemStatusHero
        status={props.systemStatus}
        missionProgress={props.missionProgress}
        freshnessLevel={props.freshnessLevel}
        freshnessLabel={props.freshnessLabel}
        onShowNodes={props.onShowNodes}
        onShowMissions={props.onShowMissions}
        onShowAgents={props.onShowAgents}
        trustMode={props.trustMode}
        onTrustModeChange={props.onTrustModeChange}
        digest={props.digest}
        awayAtMs={props.awayAtMs}
        briefText={props.briefText}
        triageSummary={props.triageSummary}
        onOpenInbox={props.onOpenInbox}
      />
      {props.interruptBanner}
      {!managedPush && props.actionableNeeds.length > 0 && (
        <NeedsYou
          items={props.actionableNeeds}
          onOpenAgent={props.onOpenAgent}
          showJudgeHint={false}
        />
      )}
      {!managedPush && props.approvals}
      <MissionCompletionCard
        model={props.missionProgress}
        trustMode={props.trustMode}
        onShowMissions={props.onShowMissions}
        onShowFeatures={props.onShowFeatures}
      />
      <AgentsNowCard
        model={props.agents}
        trustMode={props.trustMode}
        cadenceById={props.agentCadenceById}
        onOpenAgent={props.onOpenAgent}
      />
      {props.masterControl}
    </>
  );
}
