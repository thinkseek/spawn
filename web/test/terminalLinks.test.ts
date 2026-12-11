// Unit tests for the xterm http(s) link finder/provider
// (web/src/terminalLinks.ts). Run: `node --test web/test/terminalLinks.test.ts`.

import assert from "node:assert/strict";
import { test } from "node:test";

import { createTerminalLinkProvider, findTerminalLinks, type TerminalLinkRow } from "../src/terminalLinks.ts";

/** Lay `lines` out on a `cols`-wide grid the way xterm wraps them; wide CJK
 * characters take two cells (the trailing cell is ""). */
function grid(lines: readonly string[], cols: number): TerminalLinkRow[] {
  const rows: TerminalLinkRow[] = [];
  for (const line of lines) {
    let cells: string[] = [];
    let wrapped = false;
    for (const char of line) {
      const wide = /[\u3000-\u9fff\uff00-\uffef]/.test(char);
      if (cells.length + (wide ? 2 : 1) > cols) {
        rows.push({ cells, isWrapped: wrapped });
        cells = [];
        wrapped = true;
      }
      cells.push(char);
      if (wide) cells.push("");
    }
    while (cells.length < cols) cells.push(" ");
    rows.push({ cells, isWrapped: wrapped });
  }
  return rows;
}

const urls = (line: string): string[] => findTerminalLinks(grid([line], 400), 0).map((link) => link.text);

function provide(rows: readonly TerminalLinkRow[], line: number, open: (url: string) => void = () => {}) {
  const provider = createTerminalLinkProvider((y) => rows[y], open);
  let links: Parameters<Parameters<typeof provider.provideLinks>[1]>[0];
  provider.provideLinks(line, (result) => {
    links = result;
  });
  return links;
}

test("stitches a URL wrapped across rows and maps 1-based inclusive ranges", () => {
  const url = "https://github.com/thinkseek/spawn/pull/626/checks?check_run_id=123456";
  const rows = grid(["$ echo", `CI: ${url} done`], 20);
  for (const line of [2, 3, 4, 5]) {
    const links = provide(rows, line);
    assert.ok(links, `links for buffer line ${line}`);
    assert.equal(links.length, 1);
    assert.equal(links[0].text, url);
    assert.deepEqual(links[0].range.start, { x: 5, y: 2 });
    const endIndex = 4 + url.length - 1;
    assert.deepEqual(links[0].range.end, { x: (endIndex % 20) + 1, y: 2 + Math.floor(endIndex / 20) });
  }
  assert.equal(provide(rows, 1), undefined, "unrelated row has no links");
});

test("columns account for wide CJK characters before the URL", () => {
  const [link] = findTerminalLinks(grid(["日志：https://a.dev/x 完成"], 80), 9);
  assert.equal(link.text, "https://a.dev/x");
  assert.deepEqual(link.range, { start: { x: 7, y: 10 }, end: { x: 21, y: 10 } });
});

test("trims trailing prose punctuation, quotes, CJK punctuation and ellipsis", () => {
  assert.deepEqual(urls("see https://example.com/a."), ["https://example.com/a"]);
  assert.deepEqual(urls("go https://example.com/a?x=1, then https://example.com/b!"), [
    "https://example.com/a?x=1",
    "https://example.com/b",
  ]);
  assert.deepEqual(urls('"https://example.com/q" and \'https://example.com/r\''), [
    "https://example.com/q",
    "https://example.com/r",
  ]);
  assert.deepEqual(urls("PR 已创建：https://github.com/o/r/pull/7，请查看。"), ["https://github.com/o/r/pull/7"]);
  assert.deepEqual(urls("「https://example.com/c」“https://example.com/d”"), [
    "https://example.com/c",
    "https://example.com/d",
  ]);
  assert.deepEqual(urls("wait https://example.com/e… ok"), ["https://example.com/e"]);
});

test("keeps balanced brackets and drops unmatched closers", () => {
  assert.deepEqual(urls("https://en.wikipedia.org/wiki/Rust_(programming_language)"), [
    "https://en.wikipedia.org/wiki/Rust_(programming_language)",
  ]);
  assert.deepEqual(urls("[docs](https://example.com/docs)."), ["https://example.com/docs"]);
  assert.deepEqual(urls("(see https://example.com/a_(b)), {https://example.com/c}"), [
    "https://example.com/a_(b)",
    "https://example.com/c",
  ]);
});

test("matches only http(s) URLs", () => {
  assert.deepEqual(urls("javascript:alert(1) data:text/html,x file:///etc/passwd ftp://h/x"), []);
  assert.deepEqual(urls("https:// http://"), []);
  assert.deepEqual(urls("dev: http://localhost:3000/x"), ["http://localhost:3000/x"]);
});

test("activates only on Cmd/Ctrl+click", () => {
  const opened: string[] = [];
  const links = provide(grid(["open https://example.com/pr/1"], 80), 1, (url) => opened.push(url));
  assert.ok(links);
  links[0].activate({ metaKey: false, ctrlKey: false });
  assert.deepEqual(opened, []);
  links[0].activate({ metaKey: true, ctrlKey: false });
  links[0].activate({ metaKey: false, ctrlKey: true });
  assert.deepEqual(opened, ["https://example.com/pr/1", "https://example.com/pr/1"]);
});
