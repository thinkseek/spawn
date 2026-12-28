import assert from "node:assert/strict";
import { test } from "node:test";

test("switching T3 terminal while send is pending drops late failure and never restores text into the new terminal", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.assign(MiniElement.prototype, {
    getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }),
    scrollIntoView: () => {},
    focus: () => {},
  });
  Object.assign(win, {
    matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
  });
  if (typeof globalThis.ResizeObserver === "undefined") {
    Object.defineProperty(globalThis, "ResizeObserver", {
      configurable: true,
      value: class {
        observe() {}
        disconnect() {}
      },
    });
  }
  await import("./harness/tsxLoader.ts");
  const { createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { StandaloneTerminalView } = await import("../src/components/agents/StandaloneTerminalView.tsx");
  const { setLocale } = await import("../src/i18n.ts");
  setLocale("en");

  const addrA = "n252/t3-a";
  const addrB = "n252/t3-b";
  const agents = [addrA, addrB].map((address) => ({
    address,
    machine: "n252",
    name: address.split("/")[1],
    origin: { kind: "external" },
    state: { state: "live" },
    cwd: "/home/tiger",
    title: address,
    argv: ["t3"],
    labels: { "spawn.carrier": "t3_code" },
    cols: 80,
    rows: 24,
    agent: "codex",
    agent_status: "idle",
    turn: 1,
    keep: true,
  }));
  const makeSnapshot = (address: string) => ({
    address,
    cols: 80,
    rows: 24,
    live_state: { state: "live" },
    title: address,
    fidelity: { fidelity: "styled_vt", alt_screen: false, styled_lines: [] },
    plain_lines: [],
    agent: "codex",
    agent_status: "idle",
    blocker_visible: false,
    choices: [],
    t3_json: JSON.stringify({
      title: address,
      status: "idle",
      messages: [],
      pending_requests: [],
    }),
    guard: "0".repeat(64),
  });

  const sent: Array<{ url: string; text: string }> = [];
  let rejectPendingA: ((err: Error) => void) | null = null;

  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (init?.method === "POST" && url.includes("/action")) {
      const body = JSON.parse(String(init.body ?? "{}")) as { text?: string };
      sent.push({ url, text: body.text ?? "" });
      if (url.includes(encodeURIComponent(addrA))) {
        return await new Promise<Response>((_resolve, reject) => {
          rejectPendingA = reject;
        });
      }
      return Response.json({ ok: true, status: "accepted" }, { status: 202 });
    }
    if (url.includes("/api/agents") && !url.includes("/snapshot") && !url.includes("/screen")) {
      return Response.json({ agents, count: agents.length });
    }
    if (url.includes(encodeURIComponent(addrA))) {
      return Response.json(makeSnapshot(addrA));
    }
    if (url.includes(encodeURIComponent(addrB))) {
      return Response.json(makeSnapshot(addrB));
    }
    return Response.json({});
  });

  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => root.unmount());

  const role = { kind: "owner" as const };
  const onBack = () => {};

  // 1. Mount terminal A and send a message whose POST stays pending.
  root.render(createElement(StandaloneTerminalView, { address: addrA, role, onBackToConsole: onBack }));
  await miniSettle();
  const findTextarea = () =>
    container.find("composer textarea", (el) => el.tagName === "TEXTAREA") as unknown as {
      value: string;
    };
  const textareaA = findTextarea();
  textareaA.value = "msg for A";
  miniFire(textareaA as never, "input", { target: textareaA });
  miniFire(textareaA as never, "change", { target: textareaA });
  await miniSettle();
  const formA = container.find("composer form", (el) => el.tagName === "FORM");
  miniFire(formA, "submit");
  await miniSettle();
  assert.equal(sent.length, 1);
  assert.ok(sent[0].url.includes(encodeURIComponent(addrA)));
  assert.equal(sent[0].text, "msg for A");
  assert.ok(rejectPendingA, "expected pending request for terminal A");

  // 2. Switch directly to terminal B while A's request is still in flight.
  root.render(createElement(StandaloneTerminalView, { address: addrB, role, onBackToConsole: onBack }));
  await miniSettle();

  // 3. Reject A's deferred request; B's composer must remain clean and empty.
  rejectPendingA!(new Error("boom-from-A"));
  await miniSettle();

  const textareaB = findTextarea();
  assert.equal(textareaB.value, "", "A's failed text must not leak into B's composer");
  assert.ok(!container.textContent.includes("boom-from-A"), "A's error must not leak into B");

  // 4. Attempting to submit B's empty composer sends nothing.
  const formB = container.find("composer form", (el) => el.tagName === "FORM");
  miniFire(formB, "submit");
  await miniSettle();
  assert.equal(sent.length, 1, "submitting from B must never re-send A's text");
});
