// Pure Agent Runtime entry point: explicit wire/protocol exports + ANSI SGR tokenizer.
export type {
  AgentEtagEntry,
  AgentFetch,
  AgentHttpError,
  AgentPhase,
  AgentResponseLike,
  AgentResult,
  AgentsListResponse,
  AgentStatus,
  DiscoveredTerminal,
  SendPolicy,
  SessionDiscoveryStatus,
  StatusPrecondition,
  TerminalLiveState,
  TuiAction,
  TuiActionOutcome,
  TuiChoice,
  TuiSnapshot,
} from "./agent-runtime/types.ts";
export {
  parseAgentsListResponse,
  parseDiscoveredTerminal,
  parseDiscoveryStatus,
  parseLiveState,
  parseTuiActionOutcome,
  parseTuiSnapshot,
  validateTerminalAddress,
  type JsonObj,
} from "./agent-runtime/validators.ts";
export { agentsListUrl, agentActionUrl, agentSnapshotUrl } from "./agent-runtime/urls.ts";
export {
  classifyAgentHttpError,
  fetchAgentsWithFetch,
  fetchAgentSnapshotWithFetch,
  postAgentActionWithFetch,
} from "./agent-runtime/http.ts";
export {
  evaluateActionCapabilities,
  guardRefusal,
  isForbiddenErrorKind,
  pickAddressData,
  reduceDiscovery,
  reduceSnapshot,
  snapshotFromState,
  terminalFetchFailure,
  visibleAgentsForRole,
  mergeLiveAgentsIntoSummary,
  withStaleGuard,
  PLAIN_TEXT_GUARDED_MSG,
  type ActionCapabilities,
  type AgentDiscoveryState,
  type BuildRefusal,
  type DiscoveryEvent,
  type GuardedCapability,
  type GuardedDisableReason,
  type SnapshotEvent,
  type SnapshotLoadState,
  type TerminalAccessErrorState,
} from "./agent-runtime/snapshot.ts";
export {
  capabilitiesOfLatestSnapshot,
  isStaleSnapshotFetch,
  snapshotPredatesAction,
  type LatestSnapshot,
} from "./agent-runtime/actions.ts";

export type AnsiColorTone =
  | "muted"
  | "danger"
  | "success"
  | "warning"
  | "info"
  | "purple"
  | "accent"
  | "bright";

export interface StyledSpan {
  text: string;
  bold: boolean;
  dim: boolean;
  underline: boolean;
  inverse: boolean;
  fg: AnsiColorTone | null;
  bg: AnsiColorTone | null;
}

type SgrStyle = Omit<StyledSpan, "text">;
const defaultSgrStyle = (): SgrStyle => ({
  bold: false,
  dim: false,
  underline: false,
  inverse: false,
  fg: null,
  bg: null,
});
const SGR_TONES: readonly AnsiColorTone[] = [
  "muted",
  "danger",
  "success",
  "warning",
  "info",
  "purple",
  "accent",
  "bright",
];
const fgToneFromCode = (code: number): AnsiColorTone | null =>
  code >= 30 && code <= 37
    ? SGR_TONES[code - 30]
    : code >= 90 && code <= 97
      ? SGR_TONES[code - 90]
      : null;

function applySgrParams(style: SgrStyle, rawParams: string): SgrStyle {
  let next = { ...style };
  const parts = rawParams === "" ? ["0"] : rawParams.split(";");
  for (let i = 0; i < parts.length; i++) {
    const code = Number.parseInt(parts[i] || "0", 10);
    if (!Number.isFinite(code)) continue;
    if (code === 0) next = defaultSgrStyle();
    else if (code === 1) next.bold = true;
    else if (code === 2) next.dim = true;
    else if (code === 4) next.underline = true;
    else if (code === 7) next.inverse = true;
    else if (code === 22) {
      next.bold = false;
      next.dim = false;
    } else if (code === 24) next.underline = false;
    else if (code === 27) next.inverse = false;
    else if (code === 39) next.fg = null;
    else if (code === 49) next.bg = null;
    else if ((code >= 30 && code <= 37) || (code >= 90 && code <= 97))
      next.fg = fgToneFromCode(code);
    else if ((code >= 40 && code <= 47) || (code >= 100 && code <= 107))
      next.bg = fgToneFromCode(code - 10);
    else if (code === 38 || code === 48 || code === 58) {
      if (parts[i + 1] === "5") i += 2;
      else if (parts[i + 1] === "2") i += 4;
    }
  }
  return next;
}

const ANSI_SEQUENCE_RE = /\u001b\[([0-9;]*)m|\u001b\[[0-9;?]*[@-~]/g;

export function parseStyledLine(line: string): StyledSpan[] {
  const spans: StyledSpan[] = [];
  let style = defaultSgrStyle(),
    lastIndex = 0;
  ANSI_SEQUENCE_RE.lastIndex = 0;
  for (let m = ANSI_SEQUENCE_RE.exec(line); m; m = ANSI_SEQUENCE_RE.exec(line)) {
    if (m.index > lastIndex) spans.push({ text: line.slice(lastIndex, m.index), ...style });
    if (m[1] !== undefined) style = applySgrParams(style, m[1]);
    lastIndex = m.index + m[0].length;
  }
  if (lastIndex < line.length) spans.push({ text: line.slice(lastIndex), ...style });
  return spans;
}
