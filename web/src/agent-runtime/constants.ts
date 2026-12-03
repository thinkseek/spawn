// Shared numeric limits and fail-closed regular expressions for the
// Agent Runtime wire protocol.

export const SCREEN_GUARD_RE = /^0[xX][0-9a-fA-F]{1,16}$/;
export const ASCII_CONTROL_OR_SPACE_RE = /[\u0000-\u0020\u007f-\u009f\s]/;

// `TerminalAddress::parse` -> `has_valid_terminal_segment` in
// crates/spawn-core/src/tui.rs additionally forbids `? # % \` in every
// segment (they break query/fragment/percent/backslash grammar).
export const TERMINAL_ADDRESS_FORBIDDEN_RE = /[?#%\\]/;
// Rust `MAX_TERMINAL_ADDRESS_BYTES`; Rust counts UTF-8 bytes (`str::len`),
// not UTF-16 code units.
export const MAX_TERMINAL_ADDRESS_BYTES = 256;
export const MAX_QUEUE_TEXT_BYTES = 8192;
export const MAX_QUEUE_KEY_BYTES = 240;
export const DEFAULT_QUEUE_LIST_LIMIT = 50;
export const MAX_QUEUE_LIST_LIMIT = 200;
export const MAX_LEDGER_BATCH_EVENTS = 200;
export const DEFAULT_QUEUE_LEASE_MS = 60_000;
export const MAX_AFTER_KEY_BYTES = 256;
export const DEFAULT_AGENT_EVENTS_LIMIT = 100;
export const MAX_AGENT_EVENTS_LIMIT = 1000;
export const MAX_RETAINED_AGENT_EVENTS = 250;

export const AFTER_KEY_CONTROL_RE = /[\u0000-\u001f\u007f-\u009f]/;
export const UTF8_ENCODER = new TextEncoder();
export const GUARD_MISMATCH_RE = /expected\s+(0x[0-9a-fA-F]{1,16}),\s*got\s+(0x[0-9a-fA-F]{1,16})/i;
