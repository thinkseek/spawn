import { fetchSessionTail, type SessionDetail } from "./api.ts";
import {
  fetchCommands,
  fetchJudgements,
  type CommandRecord,
  type JudgementRecord,
} from "./fleet.ts";
import { useStorePoll, type PollResult } from "./storePoll.ts";

const TAIL_EVENTS = 200;
const LIVE = ["fleet", "overview"] as const;

export interface SessionContextPoll {
  judgements: PollResult<JudgementRecord[]>;
  commands: PollResult<CommandRecord[]>;
  tail: PollResult<SessionDetail>;
}

export function useSessionContextPoll(sessionId: string): SessionContextPoll {
  const judgements = useStorePoll<JudgementRecord[]>(
    `session:judgements:${sessionId}`,
    (signal) => fetchJudgements(sessionId, signal),
    5_000,
    { live: LIVE },
  );
  const commands = useStorePoll<CommandRecord[]>(
    `session:commands:${sessionId}`,
    (signal) => fetchCommands(sessionId, signal),
    5_000,
    { live: LIVE },
  );
  const tail = useStorePoll<SessionDetail>(
    `session:tail:${sessionId}`,
    (signal) => fetchSessionTail(sessionId, TAIL_EVENTS, signal),
    5_000,
    { live: LIVE },
  );
  return { judgements, commands, tail };
}
