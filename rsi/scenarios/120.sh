#!/bin/sh
# Black box 120: HomeView on affectUI — builds, passes web tests, SSR renders
# full/empty fixtures in dark/light themes with expected text, KPI charts, no
# undefined/NaN/[object Object], and all rendered --aui-* tokens resolved.
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
# needs: controller:web/node_modules/
set -eu

asserted=""
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"
bb_init_web_world 120 node npm find sed
export TZ=UTC
bb_stage_web

# (1) build and web tests
if (cd "$WORK/web" && npm run build -- --configLoader runner --outDir "$WORK/dist") >"$WORK/build.out" 2>&1; then
    note "(1) checked: the UI builds"
else
    check_failed "(1) UI does not build: $(grep -E 'error|Error' "$WORK/build.out" | head -n 5 | tr '\n' ' ' | head -c 500)"
fi
if (cd "$WORK/web" && node --test) >"$WORK/test.out" 2>&1; then
    note "(1) checked: $(sed -n 's/^. pass //p' "$WORK/test.out" | tail -n 1) web tests pass"
else
    check_failed "(1) a web test fails: $(grep -E '^. fail|not ok' "$WORK/test.out" | head -n 3 | tr '\n' ' ')"
fi

# (2)-(5) SSR render
mkdir -p "$WORK/web/ssr"
cat >"$WORK/web/ssr/entry.tsx" <<'TSX'
import { writeFileSync } from "node:fs";
import { renderToString } from "react-dom/server";
import { HomeView } from "../src/components/home/HomeView";
import type { HomeData } from "../src/components/home/HomeView";
import { coreLinesView } from "../src/coreLines.ts";
import type { CoreLinesAnswer } from "../src/coreLines.ts";
import { needsSummary } from "../src/home";
import type { MissionsToday, NeedItem } from "../src/home";
import { figureState } from "../src/interventions.ts";
import type { InterventionsAnswer } from "../src/interventions.ts";

const out = process.argv[2];
const now = Date.UTC(2026, 10, 13, 12, 0, 0), H = 3_600_000;
const needs: NeedItem[] = [
  { key: "need-halt", tone: "act", title: "Mission #4 halted", detail: "made-up halt reason, gate refused",
    since_ms: now - 10 * 60_000, command: "spawn mission resume 4 --halt 91", resume: { mission: 4, halt: 91 }, session: null, judge: null },
  { key: "need-alert", tone: "know", title: "Made-up alert disk-low", detail: "made-up alert detail line",
    since_ms: now - H, command: null, session: "session_madeup", judge: "spawn alert judge disk-low false|stale|duplicate" },
];
const missions: MissionsToday = {
  rows: [{ id: 4, name: "Made-up mission", halted: null, paused: false,
    inFlight: [{ task_id: 301, title: "made-up task title", state: "running", since_ms: now - 60_000, conflicts: 0, earlierConflicts: 0, conflictText: null }],
    landedToday: 2, lastRejection: { task_id: 299, verdict: "rejected", reason: "made-up rejection reason", at_ms: now - 2 * H } }],
  quiet: [{ id: 6, name: "Quiet made-up mission", idle_ms: 3 * H }], closed: 3,
};
const item = (at: number, kind: string, line: string) => ({
  kind, at_ms: at, principal: "owner", agent: "worker-alpha", session: "s1", line, commands: [11, 12], attempts: 1, outcome: "taken",
});
const answer = (window: string, total: number, hours: number): InterventionsAnswer => ({
  window, since_ms: now - (window === "24h" ? 24 : 168) * H, until_ms: now, agent_hours: hours, total,
  by_kind: { command: total }, retries: 1, per_agent_hour: total / hours,
  items: Array.from({ length: total }, (_, n) => item(now - (n + 1) * H, "command", `made-up intervention ${n + 1}`)),
});
const day = figureState(answer("24h", 2, 8), null), week = figureState(answer("7d", 5, 40), null);
const trend = Array.from({ length: 7 }, (_, n) => ({ day: `11-${String(7 + n).padStart(2, "0")}`, value: 1100 + 30 * n }));
const core: CoreLinesAnswer = {
  lines: [
    { line: "performance",
      north_star: { key: "perf.latency", name: "Made-up latency", unit: "ms", value: 1234, range: { max: 2000 }, state: "in", trend },
      guardrails: [{ key: "perf.guard", name: "Made-up guard", unit: "count", value: 3, range: { max: 5 }, state: "in", trend: [] }] },
    { line: "sustainability",
      north_star: { key: "rec.age", name: "Made-up restore age", unit: "days", value: null, range: { max: 2 }, state: "not_collected", measuring_since_ms: now - 3 * 24 * H },
      guardrails: [{ key: "rec.guard", name: "Uncollected made-up guard", unit: "count", value: null, range: null, state: "not_collected" }] },
  ],
  ranges_file: null, ranges_error: null, ignored_ranges: [],
  drills: [
    { name: "made-up drill A", source: "unit drill-a", passed_at_ms: null, last: null },
    { name: "made-up drill B", source: null, passed_at_ms: null },
  ],
};
const base = {
  now, back: null, talk: <span>made-up talk box</span>, onOpenAgent: () => {}, onShowMissions: () => {},
  digest: { since_ms: now - 24 * H, away: false, landed: 2, sentBack: 1, alerts: 1, entries: [], bands: [] },
};
const full: HomeData = {
  ...base, needs, missions,
  agents: {
    working: [{ session_id: "s1", name: "worker-alpha", task: "T301", doing: "editing a made-up file", since_ms: now - 30_000 }],
    idle: [{ session_id: "s2", name: "worker-beta", since_ms: now - 15 * 60_000 }],
  },
  notes: { shown: [{ text: "made-up supervisor note", at_ms: now - 60_000, taskStates: "T301 running" }], more: 0, earlier: 0, settled: 0 },
  allNotes: [{ text: "made-up supervisor note", at_ms: now - 60_000, settled: false, tasks: "T301 running", current: true }],
  interventions: { day, week }, coreLines: { answer: core, error: null },
};
const empty: HomeData = {
  ...base, needs: [], missions: { rows: [], quiet: [], closed: 0 }, agents: { working: [], idle: [] },
  notes: { shown: [], more: 0, earlier: 0, settled: 0 }, allNotes: [],
  interventions: { day: figureState(null, "made-up failure 500"), week: figureState(null, "made-up failure 500") },
  coreLines: { answer: null, error: null },
};
const view = coreLinesView(core, now);
const words = (st: ReturnType<typeof figureState>) => (st.kind === "view" ? [st.view.figure, st.view.count] : []);
const expectFull = [
  ...needs.flatMap((n) => [n.title, n.detail ?? "", n.command ?? "", n.judge ?? ""]),
  "Should not have been raised?", needsSummary(needs), "Made-up mission", "made-up task title",
  `Idle: ${missions.quiet.map((r) => `#${r.id} ${r.name}${r.paused ? " (paused)" : ""}`).join(", ")}`, "3 closed",
  "worker-alpha", "worker-beta", "made-up supervisor note", ...words(day), ...words(week),
  ...view.rows.flatMap((r) => [r.north_star.name, r.north_star.value, r.north_star.range, ...r.guardrails.map((g) => g.value)]),
  ...view.drills.map((d) => d.text),
].filter((t) => t !== "");
const expectEmpty = ["Nothing needs you.", "No active missions with tasks right now.", "Could not read the interventions: made-up failure 500"];
const charts = view.rows.map((r) => `${r.north_star.name} chart`);
const render = (data: HomeData, theme: string) => renderToString(<div data-theme={theme}><HomeView {...data} /></div>);
writeFileSync(out, JSON.stringify({ renders: [
  { name: "full", theme: "dark", html: render(full, "dark"), expect: expectFull, charts },
  { name: "full", theme: "light", html: render(full, "light"), expect: expectFull, charts },
  { name: "empty", theme: "dark", html: render(empty, "dark"), expect: expectEmpty, charts: [] },
] }));
TSX
if ! (cd "$WORK/web" && npx --no-install vite build --configLoader runner --ssr ssr/entry.tsx --outDir ssr-out) >"$WORK/ssr-build.out" 2>&1; then
    check_failed "(2) SSR build of HomeView failed: $(grep -E 'error|Error|not exported|Could not resolve' "$WORK/ssr-build.out" | sed 's/\x1b\[[0-9;]*m//g' | head -n 3 | tr '\n' ' ' | head -c 400)"
else
    entry=$(find "$WORK/web/ssr-out" -name 'entry.*js' | head -n 1)
    [ -n "$entry" ] || harness "SSR build wrote no entry"
    cat >"$WORK/window.mjs" <<'JS'
const store = () => { const m = new Map(); return { getItem: (k) => m.get(k) ?? null, setItem: (k, v) => m.set(k, String(v)), removeItem: (k) => m.delete(k) }; };
Object.assign(globalThis, { window: globalThis, location: new URL("http://127.0.0.1/"),
  localStorage: store(), sessionStorage: store(), fetch: () => Promise.reject(new Error("no fetch in render")) });
JS
    if ! (cd "$WORK/web" && node --import "$WORK/window.mjs" "$entry" "$WORK/renders.json") >"$WORK/ssr-run.out" 2>&1; then
        check_failed "(2) SSR render failed: $(grep -m 3 -E 'Error|at ' "$WORK/ssr-run.out" | tr '\n' ' ' | head -c 400)"
    else
        cat >"$WORK/check.mjs" <<'JS'
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
const [renders, web] = process.argv.slice(2);
const { renders: list } = JSON.parse(readFileSync(renders, "utf8"));
const unescape = (s) => s.replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"').replace(/&#x27;|&#39;/g, "'").replace(/&amp;/g, "&");
const rules = (css) => [...css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{([^{}]*)\}/g)].map((m) => {
  const decls = new Map();
  for (const d of m[2].split(";")) { const i = d.indexOf(":"); if (i > 0) decls.set(d.slice(0, i).trim(), d.slice(i + 1).trim()); }
  return { selector: m[1].trim(), decls };
});
const styles = join(web, "src/styles");
const files = readdirSync(styles).filter((n) => n.endsWith(".css") && n !== "aui.css").map((n) => join(styles, n));
files.push(join(web, "src/index.css"));
if (readdirSync(styles).includes("aui.css")) files.push(join(styles, "aui.css"));
const all = files.flatMap((f) => rules(readFileSync(f, "utf8")));
const resolver = (theme) => {
  const tokens = new Map();
  for (const r of all) {
    if (!r.selector.includes(`[data-theme="${theme}"]`) && !/(^|\s)@theme\b/.test(r.selector)) continue;
    for (const [k, v] of r.decls) if (k.startsWith("--")) tokens.set(k, v);
  }
  return (name) => {
    let v = tokens.get(name);
    for (let depth = 0; v !== undefined && depth < 8; depth++) {
      const ref = /^var\((--[\w-]+)\s*(?:,[^)]*)?\)$/.exec(v);
      if (!ref) return v;
      v = tokens.get(ref[1]);
    }
    return v ?? null;
  };
};
for (const r of list) {
  const at = `(${r.name}, ${r.theme})`;
  const styleless = r.html.replace(/<style[\s\S]*?<\/style>/g, "");
  const text = unescape(styleless.replace(/<[^>]*>/g, " ")).replace(/\s+/g, " ");
  for (const want of r.expect)
    if (!text.includes(want.replace(/\s+/g, " "))) console.log(`FAIL (2) ${at} rendered text lacks [${want}]`);
  for (const label of r.charts) {
    const re = new RegExp(`aria-label="${label.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`);
    if (!re.test(unescape(r.html))) console.log(`FAIL (3) ${at} no element labelled [${label}…]`);
  }
  const attrs = [...styleless.matchAll(/="([^"]*)"/g)].map((m) => unescape(m[1])).join(" ");
  for (const bad of ["undefined", "NaN", "[object Object]"])
    if (text.includes(bad) || attrs.includes(bad)) console.log(`FAIL (4) ${at} render says [${bad}]`);
  const res = resolver(r.theme);
  const names = new Set([...r.html.matchAll(/var\((--aui-[a-z0-9-]+)/g)].map((m) => m[1]));
  if (names.size === 0) console.log(`FAIL (5) ${at} render reads no --aui- name`);
  for (const name of [...names].sort())
    if (res(name) === null) console.log(`FAIL (5) ${at} ${name} unresolved for ${r.theme}`);
  console.log(`OK ${at} ${r.expect.length} texts, ${r.charts.length} charts, ${names.size} --aui- names`);
}
JS
        node "$WORK/check.mjs" "$WORK/renders.json" "$WORK/web" >"$WORK/check.out" 2>&1 ||
            harness "render check failed: $(head -c 300 "$WORK/check.out")"
        grep '^FAIL ' "$WORK/check.out" | sed 's/^FAIL //' | while IFS= read -r line; do check_failed "$line"; done
        [ "$(grep -c '^OK ' "$WORK/check.out")" -eq 3 ] || harness "render check read $(grep -c '^OK ' "$WORK/check.out") renders, not 3"
        sed -n 's/^OK /120: (2)-(5) checked: /p' "$WORK/check.out" >&2
    fi
fi

bb_expect_failures_empty
echo "120: Home renders from its data on the kit, every kept text word for word, in both themes"
exit 0
