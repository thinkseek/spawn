// The geometric invariants the browser journeys assert (docs/ui-blueprint.md,
// Layer 4), as pure functions of `DOMRect`-shaped boxes (`{x, y, width,
// height}`), so web/test/e2eGeometry.test.ts checks them without a browser.

/** A box's edges. */
export function edges(box) {
  return { left: box.x, top: box.y, right: box.x + box.width, bottom: box.y + box.height };
}

/** The vertical centre of a box. */
export function centerY(box) {
  return box.y + box.height / 2;
}

/** Whether every box shares one row: their vertical centres differ by at
 * most `tolerance` pixels. */
export function alignedRow(boxes, tolerance = 3) {
  if (boxes.length < 2) return true;
  const centres = boxes.map(centerY);
  return Math.max(...centres) - Math.min(...centres) <= tolerance;
}

/** The area two boxes share (0 when they only touch). */
export function overlapArea(a, b) {
  const one = edges(a);
  const two = edges(b);
  const width = Math.min(one.right, two.right) - Math.max(one.left, two.left);
  const height = Math.min(one.bottom, two.bottom) - Math.max(one.top, two.top);
  return width > 0 && height > 0 ? width * height : 0;
}

/** Whether no two of the boxes overlap. */
export function noneOverlap(boxes) {
  for (let i = 0; i < boxes.length; i += 1) {
    for (let j = i + 1; j < boxes.length; j += 1) {
      if (overlapArea(boxes[i], boxes[j]) > 0) return false;
    }
  }
  return true;
}

/** Whether `inner` lies within `outer`, `slack` pixels of rounding allowed. */
export function inside(inner, outer, slack = 0.5) {
  const a = edges(inner);
  const b = edges(outer);
  return a.left >= b.left - slack && a.top >= b.top - slack && a.right <= b.right + slack && a.bottom <= b.bottom + slack;
}

/** The part of `canvas` an overlay leaves in view: left of an overlay
 * docked to its right side, above one docked to its bottom, else the whole
 * canvas (the rule the mind map pans by, featuresGraph.ts
 * `visibleCanvasRect`, in page coordinates). */
export function unobstructed(canvas, overlay) {
  if (!overlay || overlapArea(canvas, overlay) === 0) return canvas;
  const c = edges(canvas);
  const o = edges(overlay);
  if (o.left > c.left && o.left < c.right) return { x: canvas.x, y: canvas.y, width: o.left - c.left, height: canvas.height };
  if (o.top > c.top && o.top < c.bottom) return { x: canvas.x, y: canvas.y, width: canvas.width, height: o.top - c.top };
  return { x: canvas.x, y: canvas.y, width: 0, height: 0 };
}

/** Whether the box is fully in the viewport's first screen (above the fold
 * and within its width). */
export function aboveFold(box, viewport) {
  return box.y >= -0.5 && box.x >= -0.5 && box.y + box.height <= viewport.height + 0.5 && box.x + box.width <= viewport.width + 0.5;
}

/** Whether a document's scroll width fits its viewport (no sideways scroll). */
export function noHorizontalOverflow(metrics, slack = 1) {
  return metrics.scrollWidth <= metrics.innerWidth + slack;
}

/** Return inner scroll containers whose content overflows horizontally past
 * their own clientWidth (catches overflow hidden behind a root `h-dvh
 * overflow-hidden` shell). */
export function innerHorizontalOverflows(containers, slack = 2) {
  return containers.filter((c) => c.scrollWidth > c.clientWidth + slack);
}

/** Return child boxes whose right edge protrudes past their enclosing card's
 * right edge beyond `slack` px (catches uncontained tables/asides bursting out
 * of rounded cards). */
export function cardBoundaryEscapes(pairs, slack = 2) {
  return pairs.filter((p) => p.childRight > p.cardRight + slack);
}

/** Requests in `log` whose path matches `pattern`, within [from, to). */
export function requestsBetween(log, pattern, from = 0, to = Number.POSITIVE_INFINITY) {
  return log.filter((entry) => pattern.test(entry.path) && entry.at >= from && entry.at < to);
}
