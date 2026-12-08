// The UI primitive style lint (#624): web/scripts/primitiveStyleLint.ts.
// Pure: synthetic sources under a virtual web/src, plus the real tree, which
// must stay clean (the gate's `node --test` runs this file).
import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  classifyClassToken,
  lintPrimitiveClassNames,
  lintTree,
  utilityOf,
} from "../scripts/primitiveStyleLint.ts";

const SRC = "/virtual/web/src";
const FILE = `${SRC}/components/missions/Panel.tsx`;
const lint = (source: string) => lintPrimitiveClassNames(FILE, source, SRC);

test("utilityOf drops variants, the important mark and the negative sign", () => {
  assert.equal(utilityOf("md:hover:bg-red-500"), "bg-red-500");
  assert.equal(utilityOf("!rounded-lg"), "rounded-lg");
  assert.equal(utilityOf("-mt-2"), "mt-2");
  assert.equal(utilityOf("[&:hover]:shadow-sm"), "shadow-sm");
  assert.equal(utilityOf("w-[calc(100%-1rem)]"), "w-[calc(100%-1rem)]");
});

test("layout classes place a primitive; skin and typography classes are overrides", () => {
  for (const token of [
    "w-full", "h-8", "min-w-0", "max-w-full", "flex", "flex-1", "shrink-0", "grid", "col-span-2",
    "mt-2", "-mx-1", "px-3", "py-1.5", "gap-2", "space-y-1.5", "absolute", "relative", "top-0",
    "z-10", "hidden", "xl:block", "self-start", "order-1", "text-left", "text-center", "truncate",
    "border-collapse", "overflow-hidden",
  ]) {
    assert.equal(classifyClassToken(token), null, token);
  }
  for (const token of [
    "bg-red-500", "hover:bg-surface", "border", "border-red-500", "border-2", "rounded", "rounded-lg",
    "shadow-md", "ring-2", "outline-none", "text-red-500", "text-foreground", "from-blue-500", "divide-y",
  ]) {
    assert.equal(classifyClassToken(token), "skin_override", token);
  }
  for (const token of [
    "text-sm", "md:text-xl", "text-caption", "text-title-lg", "text-[13px]", "font-bold", "font-mono",
    "leading-tight", "tracking-wide", "uppercase", "italic",
  ]) {
    assert.equal(classifyClassToken(token), "typography_override", token);
  }
});

test("bg-red-500 on Badge, Button and Card is refused, whichever door they come through", () => {
  const source = [
    'import { Badge } from "../ui/badge";',
    'import { Button, Card as KitCard } from "../aui/kit";',
    "export function Panel() {",
    "  return (",
    "    <KitCard className=\"px-3 bg-red-500\">",
    '      <Badge tone="info" className="shrink-0 bg-red-500">x</Badge>',
    '      <Button className="bg-red-500 w-full" />',
    "    </KitCard>",
    "  );",
    "}",
  ].join("\n");
  assert.deepEqual(lint(source), [
    { kind: "skin_override", component: "KitCard", token: "bg-red-500", line: 5 },
    { kind: "skin_override", component: "Badge", token: "bg-red-500", line: 6 },
    { kind: "skin_override", component: "Button", token: "bg-red-500", line: 7 },
  ]);
});

test("typography overrides are their own kind, and every string of an expression is read", () => {
  const source = [
    'import { Badge } from "../ui/badge";',
    "export const A = ({ on }: { on: boolean }) => (",
    "  <Badge",
    "    className={cx(\"shrink-0\", on ? \"font-bold\" : `text-sm ${\"mt-1\"} rounded-full`)}",
    "  />",
    ");",
  ].join("\n");
  assert.deepEqual(
    lint(source).map((v) => [v.kind, v.token, v.line]),
    [
      ["typography_override", "font-bold", 4],
      ["typography_override", "text-sm", 4],
      ["skin_override", "rounded-full", 4],
    ],
  );
});

test("layout-only call sites, Spawn's own components and type-only imports pass", () => {
  const source = [
    'import { Card } from "../ui";',
    'import type { BadgeTone } from "../ui/badge";',
    'import { Skeleton } from "../ui/skeleton";',
    "export const B = (t: BadgeTone) => (",
    '  <Card className="bg-red-500 rounded-xl">',
    '    <Skeleton className="sm:col-span-2 xl:col-span-3 hidden xl:block" />',
    "  </Card>",
    ");",
  ].join("\n");
  assert.deepEqual(lint(source), []);
});

test("an allow comment with a reason exempts the element; a bare marker does not", () => {
  const withReason = [
    'import { Loading } from "../ui/skeleton";',
    "export const C = () => (",
    "  // primitive-style-allow: stands in for the app shell",
    '  <Loading className="bg-app-shell" />',
    ");",
  ].join("\n");
  assert.deepEqual(lint(withReason), []);
  const bare = withReason.replace("primitive-style-allow: stands in for the app shell", "primitive-style-allow:");
  assert.deepEqual(lint(bare), [{ kind: "skin_override", component: "Loading", token: "bg-app-shell", line: 4 }]);
});

test("the tree under web/src has no primitive style override", () => {
  const { files, violations } = lintTree(fileURLToPath(new URL("../src/", import.meta.url)));
  assert.ok(files > 100, `scanned ${files} files`);
  assert.deepEqual(violations, []);
});
