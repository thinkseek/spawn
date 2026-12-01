import type { Home } from "../../homeModel";
import { ActionRequired } from "./ActionRequired";
import { AgentsNowCard, MissionCompletionCard, SupervisorCard, SystemStatusHero } from "./Home";

/**
 * Home, top to bottom, from `GET /api/home` alone: system status (its tone
 * and every reason), the one "Action Required" card (only while something
 * waits), the supervisor (always), mission progress, and who is working.
 */
export interface HomeData {
  home: Home;
  /** Home's last read failed (what shows is the last one read). */
  error: string | null;
  onOpenAgent: (session: string) => void;
  onOpenMaster: () => void;
  onShowMissions: () => void;
  onShowAgents: () => void;
}

export function HomeView({ home, error, onOpenAgent, onOpenMaster, onShowMissions, onShowAgents }: HomeData) {
  return (
    <>
      <SystemStatusHero
        status={home.system_status}
        cluster={home.cluster}
        alwaysOn={home.always_on}
        agents={home.agents}
        missions={home.missions}
        onShowMissions={onShowMissions}
        onShowAgents={onShowAgents}
      />
      <ActionRequired
        items={home.action_required.items}
        actCount={home.action_required.act_count}
        error={error}
        onOpenAgent={onOpenAgent}
      />
      <SupervisorCard supervisor={home.supervisor} onOpenAgent={onOpenAgent} onOpenMaster={onOpenMaster} />
      <MissionCompletionCard model={home.missions} onShowMissions={onShowMissions} />
      <AgentsNowCard model={home.agents} onOpenAgent={onOpenAgent} />
    </>
  );
}
