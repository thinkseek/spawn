export const PRINCIPAL_LABEL: Record<string, string> = {
  human: "You",
  spawn_supervisor: "Supervisor",
  "spawn-dispatch": "Dispatcher",
  "spawn-liveness": "Liveness",
  spawn: "Spawn",
};

const PRINCIPAL_LABEL_ZH: Record<string, string> = {
  human: "你",
  spawn_supervisor: "主控",
  "spawn-dispatch": "调度器",
  "spawn-liveness": "存活检测",
  spawn: "Spawn",
};

export function principalWords(principal: string, locale: "zh" | "en" = "en"): string {
  const table = locale === "zh" ? PRINCIPAL_LABEL_ZH : PRINCIPAL_LABEL;
  return Object.hasOwn(table, principal) ? table[principal] : principal;
}

const DIGEST_HEADER = /^Spawn dispatcher: \d+ updates? for you\b/;

export function commandGist(text: string | null): string | null {
  if (!text) return null;
  const lines = text.split("\n").map((line) => line.trim()).filter((line) => line !== "");
  if (lines.length === 0) return null;
  if (DIGEST_HEADER.test(lines[0])) {
    const items = lines.slice(1).filter((line) => line.startsWith("- ")).map((line) => line.slice(2));
    if (items.length > 0) {
      return items.length === 1 ? items[0] : `${items[0]} (+${items.length - 1} more)`;
    }
  }
  return lines[0];
}

export const KEY_LABEL: Record<string, string> = {
  escape: "Esc",
  up: "↑",
  down: "↓",
  left: "←",
  right: "→",
  enter: "Enter",
  y: "Y",
  n: "N",
};

export function commandSummary(action: string, text: string | null): string | null {
  return action === "key" ? (text ? (Object.hasOwn(KEY_LABEL, text) ? KEY_LABEL[text] : text) : null) : commandGist(text);
}

export function commandHead(principal: string, action: string, to?: string | null): string {
  return `${principalWords(principal)} → ${action === "input" && to ? to : action}`;
}

export function inputTarget(sessionId: string, name: string | null, agentId: string | null): string | null {
  return sessionId === "session_supervisor" ? "supervisor" : name || agentId || null;
}

export function commandWords(principal: string, action: string, text: string | null): string {
  const gist = commandSummary(action, text);
  return gist ? `${commandHead(principal, action)} · ${gist}` : commandHead(principal, action);
}

export interface CommandRun<T> {
  first: T;
  items: T[];
}

export function foldCommands<T extends { principal: string; action: string }>(records: readonly T[]): CommandRun<T>[] {
  const runs: CommandRun<T>[] = [];
  for (const record of records) {
    const last = runs.at(-1);
    if (last && last.first.principal === record.principal && last.first.action === record.action) {
      last.items.push(record);
    } else {
      runs.push({ first: record, items: [record] });
    }
  }
  return runs;
}

export const INPUT_FRESH_MS = 6 * 3_600_000;

export function inputAt(
  task: string,
  records: readonly { text: string | null; created_at_ms: number | null }[],
): number | null {
  return records.find((r) => r.text !== null && r.text.slice(0, 600) === task)?.created_at_ms ?? null;
}

export function inputLeads(role: string, at: number | null, now: number): boolean {
  return role === "worker" || (at !== null && now - at <= INPUT_FRESH_MS);
}
