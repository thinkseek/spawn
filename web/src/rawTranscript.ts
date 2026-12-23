// Multi-engine verbatim JSONL transcript parser for decrypted SRW1 raw session archives.

export type TranscriptRole = "user" | "assistant" | "thinking" | "tool" | "system";

export interface TranscriptItem {
  readonly id: number;
  readonly role: TranscriptRole;
  readonly title: string;
  readonly text: string;
  readonly timestamp?: string;
  readonly imageDataUrl?: string;
}

export interface ParsedTranscript {
  readonly items: TranscriptItem[];
  readonly totalLines: number;
  readonly parsedJsonLines: number;
}

const isObj = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);
const str = (v: unknown): string => (typeof v === "string" ? v : "");
const pretty = (v: unknown): string => (typeof v === "string" ? v : JSON.stringify(v, null, 2) ?? "");

function safeImageUrl(raw: unknown): string | undefined {
  const s = str(raw).trim();
  if (!s) return undefined;
  if (/^data:image\/(png|jpeg|webp);base64,[A-Za-z0-9+/=]+$/.test(s)) return s;
  if (/^[A-Za-z0-9+/=]{100,}$/.test(s)) return `data:image/png;base64,${s}`;
  return undefined;
}

function pushContentBlocks(out: TranscriptItem[], role: TranscriptRole, content: unknown, ts: string): void {
  if (typeof content === "string") {
    if (content.trim()) out.push({ id: out.length, role, title: role === "user" ? "User" : "Assistant", text: content, timestamp: ts || undefined });
    return;
  }
  if (!Array.isArray(content)) return;
  for (const part of content) {
    if (typeof part === "string" && part.trim()) {
      out.push({ id: out.length, role, title: role === "user" ? "User" : "Assistant", text: part, timestamp: ts || undefined });
      continue;
    }
    if (!isObj(part)) continue;
    const kind = str(part.type);
    if (kind === "thinking" || part.thought === true) {
      const t = str(part.thinking) || str(part.text);
      if (t.trim()) out.push({ id: out.length, role: "thinking", title: "Thinking", text: t, timestamp: ts || undefined });
    } else if (kind === "tool_use" || isObj(part.functionCall)) {
      const fc = isObj(part.functionCall) ? part.functionCall : part;
      out.push({
        id: out.length,
        role: "tool",
        title: `Tool Call: ${str(fc.name) || "tool"}`,
        text: pretty(fc.input ?? fc.args ?? ""),
        timestamp: ts || undefined,
      });
    } else if (kind === "tool_result" || isObj(part.functionResponse)) {
      const fr = isObj(part.functionResponse) ? part.functionResponse : part;
      const body = typeof fr.content === "string" ? fr.content : pretty(fr.content ?? fr.response ?? "");
      if (body.trim()) out.push({ id: out.length, role: "tool", title: fr.is_error ? "Tool Error" : "Tool Result", text: body, timestamp: ts || undefined });
    } else if (kind === "image" && isObj(part.source) && str(part.source.data)) {
      const mime = str(part.source.media_type) || "image/png";
      const url = safeImageUrl(`data:${mime};base64,${str(part.source.data)}`);
      if (url) out.push({ id: out.length, role, title: "Image", text: "", timestamp: ts || undefined, imageDataUrl: url });
    } else {
      const txt = str(part.text) || str(part.input_text) || str(part.output_text);
      if (txt.trim()) out.push({ id: out.length, role, title: role === "user" ? "User" : "Assistant", text: txt, timestamp: ts || undefined });
    }
  }
}

function parseJsonRecord(rec: Record<string, unknown>, out: TranscriptItem[]): void {
  const ts = str(rec.timestamp) || str(rec.ts) || str(rec.created_at) || str(rec.time);
  const type = str(rec.type);

  // Claude Code / T3 / Anthropic JSONL
  if ((type === "user" || type === "assistant") && isObj(rec.message)) {
    const role: TranscriptRole = type === "user" ? "user" : "assistant";
    pushContentBlocks(out, role, rec.message.content, ts);
    return;
  }

  // Antigravity (`agy` / `t3_code`) transcript JSONL
  if (type === "USER_INPUT") {
    const txt = str(rec.content);
    if (txt.trim()) out.push({ id: out.length, role: "user", title: "User", text: txt, timestamp: ts || undefined });
    return;
  }
  if (type === "PLANNER_RESPONSE") {
    const thinking = str(rec.thinking);
    if (thinking.trim()) out.push({ id: out.length, role: "thinking", title: "Thinking", text: thinking, timestamp: ts || undefined });
    const reply = str(rec.content);
    const model = str(rec.model);
    if (reply.trim()) out.push({ id: out.length, role: "assistant", title: model ? `Assistant (${model})` : "Assistant", text: reply, timestamp: ts || undefined });
    if (Array.isArray(rec.tool_calls)) {
      for (const tc of rec.tool_calls) {
        if (!isObj(tc)) continue;
        out.push({ id: out.length, role: "tool", title: `Tool Call: ${str(tc.name) || "tool"}`, text: pretty(tc.args ?? tc.arguments ?? tc.input ?? ""), timestamp: ts || undefined });
      }
    }
    return;
  }
  if (type === "GENERIC") {
    const txt = str(rec.content) || str(rec.error);
    const code = typeof rec.exit_code === "number" ? ` (exit ${rec.exit_code})` : "";
    if (txt.trim()) out.push({ id: out.length, role: "tool", title: `${str(rec.source) || "Tool Output"}${code}`, text: txt, timestamp: ts || undefined });
    return;
  }

  // Codex rollout JSONL (`response_item` / `event_msg`)
  if (type === "response_item" && isObj(rec.payload)) {
    const p = rec.payload;
    const pt = str(p.type);
    if (pt === "message") {
      const role: TranscriptRole = str(p.role) === "user" ? "user" : str(p.role) === "assistant" ? "assistant" : "system";
      pushContentBlocks(out, role, p.content, ts);
      return;
    }
    if (pt === "reasoning") {
      const summary = Array.isArray(p.summary) ? p.summary.map((s) => (isObj(s) ? str(s.text) : str(s))).filter(Boolean).join("\n") : str(p.text);
      if (summary.trim()) out.push({ id: out.length, role: "thinking", title: "Reasoning", text: summary, timestamp: ts || undefined });
      return;
    }
    if (pt === "function_call" || pt === "custom_tool_call") {
      out.push({ id: out.length, role: "tool", title: `Tool Call: ${str(p.name) || pt}`, text: pretty(p.arguments ?? p.input ?? ""), timestamp: ts || undefined });
      return;
    }
    if (pt === "function_call_output" || pt === "custom_tool_call_output") {
      out.push({ id: out.length, role: "tool", title: "Tool Output", text: pretty(p.output ?? ""), timestamp: ts || undefined });
      return;
    }
  }
  if (type === "event_msg" && isObj(rec.payload)) {
    const p = rec.payload;
    const pt = str(p.type);
    if (pt === "user_message" && str(p.message).trim()) {
      out.push({ id: out.length, role: "user", title: "User", text: str(p.message), timestamp: ts || undefined });
      return;
    }
    if (pt === "agent_message" && str(p.message).trim()) {
      out.push({ id: out.length, role: "assistant", title: "Assistant", text: str(p.message), timestamp: ts || undefined });
      return;
    }
    if (pt === "agent_reasoning" && str(p.text).trim()) {
      out.push({ id: out.length, role: "thinking", title: "Reasoning", text: str(p.text), timestamp: ts || undefined });
      return;
    }
  }

  // Generic / AGY / Gemini / PA WAL / PA Phone Trace records
  const img = safeImageUrl(rec.screenshot_b64 ?? rec.image_base64 ?? rec.screenshot);
  const rawRole = str(rec.role).toLowerCase();
  const role: TranscriptRole =
    rawRole === "user" || rawRole === "human"
      ? "user"
      : rawRole === "assistant" || rawRole === "model"
        ? "assistant"
        : rawRole === "tool"
          ? "tool"
          : "system";
  if (rec.content !== undefined || rec.parts !== undefined) {
    pushContentBlocks(out, role, rec.content ?? rec.parts, ts);
    if (img) out.push({ id: out.length, role, title: "Screenshot", text: "", timestamp: ts || undefined, imageDataUrl: img });
    return;
  }
  const text = str(rec.text) || str(rec.prompt) || str(rec.reply) || str(rec.output) || str(rec.message);
  if (text.trim() || img) {
    out.push({ id: out.length, role, title: type || rawRole || "Record", text, timestamp: ts || undefined, imageDataUrl: img });
  }
}

/** Parses verbatim UTF-8 JSONL text into structured turns without dropping raw line counts. */
export function parseRawTranscript(text: string): ParsedTranscript {
  const lines = text.split(/\r?\n/).filter((l) => l.trim().length > 0);
  const items: TranscriptItem[] = [];
  let parsedJsonLines = 0;
  for (const line of lines) {
    try {
      const parsed: unknown = JSON.parse(line);
      if (isObj(parsed)) {
        parsedJsonLines++;
        parseJsonRecord(parsed, items);
      }
    } catch {
      /* non-JSON line remains visible in Raw JSONL view */
    }
  }
  return { items, totalLines: lines.length, parsedJsonLines };
}
