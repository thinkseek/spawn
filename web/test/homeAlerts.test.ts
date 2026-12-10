// The Home alert-placement drift contract for the server-driven Home
// (PR #313's ADR-003 port onto main's #397 Home):
//
//   * the alert steps in crates/spawn-cli/src/alerts raise a closed set of
//     kinds (plus the retired `node_lost`, whose open rows are still read);
//   * crates/spawn-cli/src/serve/home/actions.rs places every one of them in
//     ALL_ALERT_KINDS and partitions that universe into CRITICAL_ALERT_KINDS
//     (always on Home), NOISY_ALERT_KINDS (log only) and the command-gated
//     remainder; an unknown kind is shown fail-open by the Rust filter;
//   * every always-action kind has an explicit English and Chinese title in
//     web/src/home.ts, and the pinned drill strings match the PR contract.
//
// The behavioral placement tests live in Rust
// (crates/spawn-cli/src/serve/home/tests.rs); this file pins the source
// contract that keeps the three sides in lockstep.

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";

import { alertTitle } from "../src/home.ts";

const REPO_ROOT = new URL("../../", import.meta.url);
const ALERTS_DIR = new URL("crates/spawn-cli/src/alerts/", REPO_ROOT);
const SPAWN_CLI_SRC = new URL("crates/spawn-cli/src/", REPO_ROOT);
const ACTIONS_RS = new URL("crates/spawn-cli/src/serve/home/actions.rs", REPO_ROOT);
const HOME_TS = new URL("web/src/home.ts", REPO_ROOT);

/** Collect every non-test `.rs` file URL recursively under `dir`. */
function collectNonTestRustFiles(dir: URL): URL[] {
  const files: URL[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (entry.name === "tests") continue;
      files.push(...collectNonTestRustFiles(new URL(`${entry.name}/`, dir)));
    } else if (
      entry.name.endsWith(".rs") &&
      entry.name !== "tests.rs" &&
      !entry.name.endsWith("_tests.rs")
    ) {
      files.push(new URL(entry.name, dir));
    }
  }
  return files;
}

/** Extract `"kind"` values from top-level `"type": "alert.fired"` object
 * literals in non-test Rust source, skipping notice-only records (such as
 * `agy_version_untested` in `serve/capabilities.rs`, which folds to
 * `state = 'notice'` and never reaches Home's open alert queue). */
function extractAlertFiredKinds(source: string): string[] {
  const kinds: string[] = [];
  const braceStack: number[] = [];
  const firedStarts = new Set<number>();
  let i = 0;
  while (i < source.length) {
    const ch = source[i];
    if (ch === "/" && source[i + 1] === "/") {
      const nl = source.indexOf("\n", i + 2);
      i = nl === -1 ? source.length : nl + 1;
      continue;
    }
    if (ch === "/" && source[i + 1] === "*") {
      const end = source.indexOf("*/", i + 2);
      i = end === -1 ? source.length : end + 2;
      continue;
    }
    if (ch === "'") {
      if (source[i + 1] === "\\" && source[i + 3] === "'") {
        i += 4;
        continue;
      }
      if (source[i + 1] !== "'" && source[i + 2] === "'") {
        i += 3;
        continue;
      }
    }
    if (ch === '"') {
      if (braceStack.length > 0 && /^"type"\s*:\s*"alert\.fired"/.test(source.slice(i))) {
        firedStarts.add(braceStack[braceStack.length - 1]);
      }
      i += 1;
      while (i < source.length) {
        if (source[i] === "\\") {
          i += 2;
        } else if (source[i] === '"') {
          i += 1;
          break;
        } else {
          i += 1;
        }
      }
      continue;
    }
    if (ch === "{") {
      braceStack.push(i);
    } else if (ch === "}") {
      const start = braceStack.pop();
      if (start !== undefined && firedStarts.has(start)) {
        const block = source.slice(start, i + 1);
        if (!/"notice"\s*:\s*true\b/.test(block)) {
          const kind = /"kind"\s*:\s*"([a-z_]+)"/.exec(block);
          if (kind) kinds.push(kind[1]);
        }
      }
    }
    i += 1;
  }
  return kinds;
}

function nonTestSource(text: string): string {
  const testModule = /\n#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*mod\s+[A-Za-z0-9_]+\b/.exec(text);
  return testModule ? text.slice(0, testModule.index) : text;
}

/** Every `kind: "..."` and `const ...KIND: &str = "..."` the alert steps
 * raise in non-test source, every non-notice `"type": "alert.fired"` emitter
 * across `crates/spawn-cli/src/`, and the kinds the module doc lists. */
function serverAlertKinds(): { raised: Set<string>; documented: Set<string> } {
  const raised = new Set<string>();
  for (const name of readdirSync(ALERTS_DIR).filter((file) => file.endsWith(".rs"))) {
    const source = nonTestSource(readFileSync(new URL(name, ALERTS_DIR), "utf8"));
    for (const match of source.matchAll(/\bkind:\s*"([a-z_]+)"/g)) raised.add(match[1]);
    for (const match of source.matchAll(/\bconst [A-Z_]*KIND: &str = "([a-z_]+)";/g)) {
      raised.add(match[1]);
    }
  }
  for (const file of collectNonTestRustFiles(SPAWN_CLI_SRC)) {
    const text = readFileSync(file, "utf8");
    if (/^\s*#!\[cfg\(test\)\]/m.test(text)) continue;
    const source = nonTestSource(text);
    for (const kind of extractAlertFiredKinds(source)) {
      raised.add(kind);
    }
  }
  const doc = readFileSync(new URL("mod.rs", ALERTS_DIR), "utf8");
  const documented = new Set(
    [...doc.matchAll(/^\/\/! - `([a-z_]+)`/gm)].map((match) => match[1]),
  );
  return { raised, documented };
}

/** Pull the string literals out of a Rust `const NAME: [&str; N] = [ ... ];`. */
function rustStringArray(source: string, name: string): string[] {
  const start = source.indexOf(`const ${name}:`);
  assert.notEqual(start, -1, `actions.rs declares ${name}`);
  const open = source.indexOf("[", start);
  const close = source.indexOf("];", open);
  assert.notEqual(close, -1, `${name} array is closed`);
  const body = source.slice(open + 1, close);
  return [...body.matchAll(/"([a-z_]+)"/g)].map((match) => match[1]);
}

/** Pull the `kind: "title"` keys out of a `Record<string, string>` map in
 * home.ts. */
function titleMapKeys(source: string, name: string): string[] {
  const marker = `const ${name}: Record<string, string> = {`;
  const start = source.indexOf(marker);
  assert.notEqual(start, -1, `home.ts declares ${name}`);
  const close = source.indexOf("\n};", start);
  assert.notEqual(close, -1, `${name} map is closed`);
  const body = source.slice(start + marker.length, close);
  return [...body.matchAll(/^\s*([a-z_]+):\s*"/gm)].map((match) => match[1]);
}

const actionsSource = readFileSync(ACTIONS_RS, "utf8");
const homeSource = readFileSync(HOME_TS, "utf8");
const ALL_KINDS = rustStringArray(actionsSource, "ALL_ALERT_KINDS");
const CRITICAL_KINDS = rustStringArray(actionsSource, "CRITICAL_ALERT_KINDS");
const NOISY_KINDS = rustStringArray(actionsSource, "NOISY_ALERT_KINDS");
const EN_TITLES = new Set(titleMapKeys(homeSource, "ALERT_TITLES"));
const ZH_TITLES = new Set(titleMapKeys(homeSource, "ALERT_TITLES_ZH"));

test("the Rust placement universe covers every kind the alert steps raise", () => {
  const { raised, documented } = serverAlertKinds();
  assert.ok(raised.size >= 30, `scanner read the Rust alert sources (got ${raised.size})`);

  const all = new Set(ALL_KINDS);
  assert.equal(ALL_KINDS.length, all.size, "ALL_ALERT_KINDS has no duplicates");
  for (const kind of raised) {
    assert.ok(all.has(kind), `raised alert kind ${kind} is placed in ALL_ALERT_KINDS`);
  }
  // The one kind no step raises any more is the retired `node_lost`: open
  // rows raised before its raiser was retired are still read and titled.
  assert.deepEqual(
    ALL_KINDS.filter((kind) => !raised.has(kind)),
    ["node_lost"],
    "only the retired node_lost is not raised today",
  );
  assert.ok(documented.has("node_lost"), "the module doc still lists node_lost");
  for (const kind of documented) {
    assert.ok(all.has(kind), `documented alert kind ${kind} is in the universe`);
  }
});

test("the Home placement lists are a disjoint partition of the universe", () => {
  assert.equal(CRITICAL_KINDS.length, 17);
  assert.equal(NOISY_KINDS.length, 7);
  const all = new Set(ALL_KINDS);
  for (const kind of CRITICAL_KINDS) {
    assert.ok(all.has(kind), `critical ${kind} is in ALL_ALERT_KINDS`);
    assert.ok(!NOISY_KINDS.includes(kind), `${kind} cannot be critical and noisy`);
  }
  for (const kind of NOISY_KINDS) {
    assert.ok(all.has(kind), `noisy ${kind} is in ALL_ALERT_KINDS`);
    assert.ok(!CRITICAL_KINDS.includes(kind), `${kind} cannot be noisy and critical`);
  }
  // Every remaining universe kind is command-gated in the Rust filter.
  const placed = new Set([...CRITICAL_KINDS, ...NOISY_KINDS]);
  assert.equal(ALL_KINDS.length, 46);
  assert.equal(ALL_KINDS.filter((kind) => !placed.has(kind)).length, 22);
});

test("remote-agent and rewrite-refused alert kinds are command-gated with explicit EN and ZH titles", () => {
  for (const kind of [
    "remote_agent_dead_letter",
    "remote_agent_unreported",
    "remote_queue_admission_blocked",
    "rewrite_refused",
    "feature_map_sync_stuck",
    "frontier_planner_stuck",
  ]) {
    assert.ok(ALL_KINDS.includes(kind), `${kind} is in ALL_ALERT_KINDS`);
    assert.ok(!CRITICAL_KINDS.includes(kind), `${kind} stays out of CRITICAL_ALERT_KINDS`);
    assert.ok(!NOISY_KINDS.includes(kind), `${kind} stays out of NOISY_ALERT_KINDS`);
    assert.ok(EN_TITLES.has(kind), `ALERT_TITLES has an English title for ${kind}`);
    assert.ok(ZH_TITLES.has(kind), `ALERT_TITLES_ZH has a Chinese title for ${kind}`);
    assert.notEqual(alertTitle({ kind, subject: "task #9" }, null, "en"), `${kind.replaceAll("_", " ")} · task #9`);
    assert.notEqual(alertTitle({ kind, subject: "task #9" }, null, "zh"), `${kind.replaceAll("_", " ")} · task #9`);
  }
});

test("every always-action alert kind has explicit English and Chinese titles", () => {
  for (const kind of CRITICAL_KINDS) {
    assert.ok(EN_TITLES.has(kind), `ALERT_TITLES has an English title for ${kind}`);
    assert.ok(ZH_TITLES.has(kind), `ALERT_TITLES_ZH has a Chinese title for ${kind}`);
    const en = alertTitle({ kind, subject: "probe" }, null, "en");
    assert.notEqual(
      en,
      `${kind.replaceAll("_", " ")} · probe`,
      `${kind} must use its authored English title, not the humanized fallback`,
    );
    const zh = alertTitle({ kind, subject: "probe" }, null, "zh");
    assert.notEqual(
      zh,
      `${kind.replaceAll("_", " ")} · probe`,
      `${kind} must use its authored Chinese title, not the humanized fallback`,
    );
  }
});

test("the ported drill and server-error titles pin the ADR-003 contract", () => {
  assert.equal(
    alertTitle({ kind: "drill_failed", subject: "drill" }, null, "en"),
    "A restore drill failed · drill",
  );
  assert.equal(
    alertTitle({ kind: "drill_failed", subject: "drill" }, null, "zh"),
    "恢复演练失败 · drill",
  );
  assert.equal(
    alertTitle({ kind: "server_error", subject: "edge" }, null, "en"),
    "A server error was recorded · edge",
  );
  assert.equal(
    alertTitle({ kind: "server_error", subject: "edge" }, null, "zh"),
    "已记录服务器错误 · edge",
  );
});

test("the code_bloat patrol alert (scripts/bloat-audit-patrol.sh) has EN and ZH titles", () => {
  // Raised by a script through spawn_alert_record, not by a Rust raiser, so it
  // stays out of ALL_ALERT_KINDS; Home renders it fail-open with this title.
  assert.ok(!ALL_KINDS.includes("code_bloat"), "code_bloat is a script alert, not a Rust raiser's kind");
  assert.equal(
    alertTitle({ kind: "code_bloat", subject: "spawn" }, null, "en"),
    "Code bloat semantic audit flagged · spawn",
  );
  assert.equal(
    alertTitle({ kind: "code_bloat", subject: "spawn" }, null, "zh"),
    "代码肥语义巡检发现问题 · spawn",
  );
});

test("a kind the title maps do not know humanizes instead of dropping the alert", () => {
  assert.equal(
    alertTitle({ kind: "some_future_kind", subject: "host" }, null, "en"),
    "some future kind · host",
  );
  // Chinese locale falls back to the English map, then the humanized kind.
  assert.equal(
    alertTitle({ kind: "some_future_kind", subject: "host" }, null, "zh"),
    "some future kind · host",
  );
});
