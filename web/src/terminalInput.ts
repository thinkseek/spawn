// Chunked interactive terminal input. xterm hands `onData` a whole paste in
// one call, but the attach protocol rejects any `input` frame above
// ATTACH_INPUT_MAX_UTF8_BYTES. The writer splits input on code point
// boundaries, drains one chunk per macrotask (so the UI stays responsive and
// a Ctrl+C keystroke can land between chunks), and closes an interrupted
// bracketed paste (`ESC[201~`) so a remote TUI never stays in paste mode.
// Pure module (no DOM, no xterm): runs under `node --test`.

import { ATTACH_INPUT_MAX_UTF8_BYTES } from "./agentAttach.ts";

export const TERMINAL_INPUT_CHUNK_BYTES = 16 * 1024;

const CTRL_C = "\x03";
const PASTE_START = "\x1b[200~";
const PASTE_END = "\x1b[201~";

/** Split `data` into chunks of at most `maxBytes` UTF-8 bytes (clamped to
 * 4..ATTACH_INPUT_MAX_UTF8_BYTES) without splitting a code point. */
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

/** Delivers one chunk; `false` (or a throw) means it was not sent. */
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
  /** Tail of the last sent chunk, so a marker split across chunks is seen. */
  private tail = "";

  constructor(send: TerminalInputSend, schedule: TerminalInputSchedule = (run) => void setTimeout(run, 0)) {
    this.send = send;
    this.schedule = schedule;
  }

  /** Queue native input. A lone Ctrl+C preempts whatever is still queued. */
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

  /** Drop queued chunks and close a bracketed paste left open mid-flight;
   * if that close cannot be sent now it goes out before the next input. */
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
