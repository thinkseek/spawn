import { ATTACH_INPUT_MAX_UTF8_BYTES } from "./agentAttach.ts";

export const TERMINAL_INPUT_CHUNK_BYTES = 16 * 1024;
const CTRL_C = "\x03";
const PASTE_START = "\x1b[200~";
const PASTE_END = "\x1b[201~";
const SGR_HOVER_MOTION_RE = /^(?:\x1b\[<(?:35|39|43|47|51|55|59|63);\d+;\d+[Mm])+$/;

/** True when `data` consists solely of unpressed `?1003h` mouse-hover reports
 *  (SGR button 35+mods or legacy X10 motion-without-button). Clicks, drags,
 *  wheel scrolls, keyboard input, and pastes always return false. */
export function isHoverOnlyMouseReport(data: string): boolean {
  if (!data.startsWith("\x1b[")) return false;
  if (SGR_HOVER_MOTION_RE.test(data)) return true;
  if (data.length % 6 !== 0 || !data.startsWith("\x1b[M")) return false;
  for (let i = 0; i < data.length; i += 6) {
    if (data.slice(i, i + 3) !== "\x1b[M") return false;
    const cb = data.charCodeAt(i + 3) - 32;
    if ((cb & 0x43) !== 3 || (cb & 0x20) === 0) return false;
  }
  return true;
}

export function chunkUtf8Input(data: string, maxBytes = TERMINAL_INPUT_CHUNK_BYTES): string[] {
  const limit = Math.min(Math.max(4, Math.floor(maxBytes) || 0), ATTACH_INPUT_MAX_UTF8_BYTES);
  const chunks: string[] = [];
  let current = "";
  let bytes = 0;
  for (const char of data) {
    const cp = char.codePointAt(0) ?? 0;
    const size = cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
    if (bytes + size > limit) {
      chunks.push(current);
      current = "";
      bytes = 0;
    }
    current += char;
    bytes += size;
  }
  if (current) chunks.push(current);
  return chunks;
}

export type TerminalInputSend = (chunk: string) => boolean;
export type TerminalInputSchedule = (run: () => void) => void;

export class TerminalInputWriter {
  private readonly send: TerminalInputSend;
  private readonly schedule: TerminalInputSchedule;
  private queue: string[] = [];
  private draining = false;
  private disposed = false;
  private pasteOpen = false;
  private needsPasteClose = false;
  private tail = "";

  constructor(send: TerminalInputSend, schedule: TerminalInputSchedule = (run) => void setTimeout(run, 0)) {
    this.send = send;
    this.schedule = schedule;
  }

  sendInput(data: string): void {
    if (this.disposed || !data) return;
    if (data === CTRL_C) {
      this.abort();
      this.emit(CTRL_C);
      return;
    }
    this.queue.push(...chunkUtf8Input(data));
    if (!this.draining) this.drain();
  }

  abort(): void {
    this.fail();
    this.recover();
  }

  dispose(): void {
    this.abort();
    this.disposed = true;
  }

  private drain(): void {
    this.draining = false;
    const chunk = this.disposed ? undefined : this.queue.shift();
    if (chunk === undefined || !this.emit(chunk) || this.queue.length === 0) return;
    this.draining = true;
    this.schedule(() => this.drain());
  }

  private deliver(chunk: string): boolean {
    try {
      return this.send(chunk) === true;
    } catch {
      return false;
    }
  }

  private recover(): boolean {
    if (this.needsPasteClose && this.deliver(PASTE_END)) this.needsPasteClose = false;
    return !this.needsPasteClose;
  }

  private fail(): void {
    this.queue = [];
    this.tail = "";
    if (this.pasteOpen) this.needsPasteClose = true;
    this.pasteOpen = false;
  }

  private emit(chunk: string): boolean {
    if (!this.recover() || !this.deliver(chunk)) {
      this.fail();
      return false;
    }
    const scan = this.tail + chunk;
    const start = scan.lastIndexOf(PASTE_START);
    const end = scan.lastIndexOf(PASTE_END);
    if (start !== end) this.pasteOpen = start > end;
    this.tail = scan.slice(1 - PASTE_END.length);
    return true;
  }
}
