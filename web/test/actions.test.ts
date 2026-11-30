// Home's one action list as the page reads it (issue #338): the server's
// `/api/actions` answer normalized, an alert's title with its agent's name,
// what shows while an answered approval hides, and the Action Required card
// rendering the server's items as they are. Which items there are, their
// tones, words, commands and counts are the server's, tested on the page's
// old fixtures in crates/spawn-cli/src/serve/actions/tests.rs.
//
// The card renders under `node --test` with react-dom's server renderer:
// the two module hooks below let node load its `.tsx` files (as in
// agentsConsoleRendered.test.ts), and nothing is added to web/package.json.

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { actionsUrl, needTitle, normalizeActions, shownActions } from "../src/actions.ts";

/** `/api/actions` as the server answers it (serve/actions.rs). */
const ANSWER = {
  generated_at_ms: 1_794_224_000_000,
  needs: [
    {
      key: "halted:7",
      tone: "act",
      kind: null,
      title: "Mission #7 Seven is halted",
      subject: null,
      detail: "gate failed twice",
      full: null,
      since_ms: 1_794_220_400_000,
      command: "spawn mission resume --id 7",
      resume: { mission: 7, halt: 4412 },
      session: null,
      judge: null,
      behind: [],
    },
    {
      key: "alert:agent_stuck:a",
      tone: "act",
      kind: "agent_stuck",
      title: "An agent looks stuck",
      subject: "session_worker_a",
      detail: "session_worker_a: agent_stuck",
      full: null,
      since_ms: 1_794_220_400_000,
      command: null,
      resume: null,
      session: "session_worker_a",
      judge: "spawn alert judge agent_stuck:a false|stale|duplicate",
      behind: ["session_worker_a:1"],
    },
    {
      key: "disk:tmpdir",
      tone: "know",
      kind: null,
      title: "Disk tmpdir: 5.0 GiB free",
      subject: null,
      detail: "under its warning (20 GiB); no execution starts under 2.0 GiB",
      full: null,
      since_ms: null,
      command: null,
      resume: null,
      session: null,
      judge: null,
      behind: [],
    },
    { key: "bad", tone: "maybe" },
  ],
  approvals: [
    {
      id: "session_worker_a:1",
      kind: "choice",
      session_id: "session_worker_a",
      agent_id: "agent_worker_a",
      backend: "herdr",
      label: "Do you want to run this command?",
      summary: "rm -rf target",
      excerpt: "",
      options: [{ id: "1", label: "Yes", keys: ["digit1"], text: null, danger: false, action: "allow" }],
      judgement: null,
      detected_at_ms: 1_794_223_990_000,
    },
  ],
  counts: { act: 2, know: 1, needs_act: 2, outages: 0 },
  unread: [{ board: "alerts", error: "HTTP 503: busy" }, { error: "no board" }],
};

test("the action list reads the server's items, counts and unread boards; anything else is a failed read", () => {
  const read = normalizeActions(ANSWER);
  assert.deepEqual(read.needs.map((need) => need.key), ["halted:7", "alert:agent_stuck:a", "disk:tmpdir"]);
  assert.deepEqual(read.needs[0].resume, { mission: 7, halt: 4412 });
  assert.deepEqual(read.needs[1].behind, ["session_worker_a:1"]);
  assert.equal(read.approvals[0].options[0].action, "allow");
  assert.deepEqual(read.counts, { act: 2, know: 1, needs_act: 2, outages: 0 });
  assert.deepEqual(read.unread, [{ board: "alerts", error: "HTTP 503: busy" }]);
  for (const raw of [null, [], { needs: [] }, { needs: "x", approvals: [] }, "<html>"]) {
    assert.throws(() => normalizeActions(raw), /not an action list/);
  }
  assert.equal(actionsUrl("zh"), "/api/actions?locale=zh");
});

test("an alert's title names its session's agent; without a name, its subject; an item of no subject, its title alone", () => {
  const [halted, stuck] = normalizeActions(ANSWER).needs;
  const names = new Map([["session_worker_a", "worker · Supply PA T222"]]);
  assert.equal(needTitle(stuck, (session) => names.get(session) ?? null), "An agent looks stuck · worker · Supply PA T222");
  assert.equal(needTitle(stuck, () => null), "An agent looks stuck · session_worker_a");
  assert.equal(needTitle({ ...stuck, session: null, subject: "mission #4, mission #7" }, () => "x"), "An agent looks stuck · mission #4, mission #7");
  assert.equal(needTitle(halted, () => "x"), "Mission #7 Seven is halted");
});

test("an answered approval hides, and the need its prompt answered shows again meanwhile, counted", () => {
  const read = normalizeActions(ANSWER);
  const all = shownActions(read, new Set());
  assert.deepEqual(all.approvals.map((item) => item.id), ["session_worker_a:1"]);
  assert.deepEqual(all.needs.map((need) => need.key), ["halted:7", "disk:tmpdir"], "a prompt answers the stuck agent");
  assert.deepEqual([all.act, all.know], [2, 1], "the server's counts, as the badge reads them");
  const hidden = shownActions(read, new Set(["session_worker_a:1"]));
  assert.deepEqual(hidden.approvals, []);
  assert.deepEqual(hidden.needs.map((need) => need.key), ["halted:7", "alert:agent_stuck:a", "disk:tmpdir"]);
  assert.deepEqual([hidden.act, hidden.know], [2, 1]);
});

// ---------------------------------------------------------------------------
// The card, rendered
// ---------------------------------------------------------------------------

process.env.NODE_ENV = "production";
const ts = (await import("typescript")).default;
const SRC = new URL("../src/", import.meta.url).href;

registerHooks({
  // The bundler's rule for `import "./x"`: the file may be x.ts or x.tsx.
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith(".") && context.parentURL?.startsWith(SRC) && !/\.[cm]?[jt]sx?$/.test(specifier)) {
      for (const suffix of [".ts", ".tsx"]) {
        const url = new URL(specifier + suffix, context.parentURL);
        if (existsSync(url)) return { url: url.href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  // node strips types by itself, but knows no JSX.
  load(url, context, nextLoad) {
    if (!url.startsWith(SRC) || !url.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
      fileName: fileURLToPath(url),
      compilerOptions: { jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 },
    });
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

test("the Action Required card renders the server's items, titles with agents' names and counts as they are", async () => {
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");
  const { ActionRequired } = await import("../src/components/home/ActionRequired.tsx");
  const render = (actions: ReturnType<typeof normalizeActions>) =>
    renderToStaticMarkup(
      createElement(ActionRequired, {
        actions: { data: actions, error: null },
        names: new Map([["session_worker_a", "worker · Supply PA T222"]]),
        onOpenAgent: () => {},
      }),
    ).replace(/<[^>]+>/g, "\n");
  const actions = normalizeActions(ANSWER);
  const shown = render(actions);
  assert.ok(shown.includes("Mission #7 Seven is halted"), shown);
  assert.ok(shown.includes("Disk tmpdir: 5.0 GiB free"), shown);
  assert.ok(shown.includes("Do you want to run this command?"), shown);
  // The page's own words are in its locale (Chinese by default).
  assert.ok(shown.includes("2 项待处理 · 1 项仅知悉"), shown);
  assert.ok(!shown.includes("An agent looks stuck"), "its prompt is shown instead");
  assert.ok(shown.includes("待处理列表未更新：alerts: HTTP 503: busy"), shown);
  // With no prompt to answer it, the stuck agent shows, by its one name.
  const unprompted = render({ ...actions, approvals: [], needs: actions.needs.map((need) => ({ ...need, behind: [] })) });
  assert.ok(unprompted.includes("An agent looks stuck · worker · Supply PA T222"), unprompted);
  assert.ok(unprompted.includes("恢复运行"), "a halted mission's resume is a button");
});
