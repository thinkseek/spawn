// Canvas rectangle visibility and reveal helpers.

import { type MindMapViewport } from "./viewport.ts";

/** A rectangle in canvas pixels, from the canvas's top-left corner. */
export interface CanvasRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** The part of a `width` x `height` canvas an inspector overlay leaves in
 * view. `overlay` is the overlay's box relative to the canvas: a panel on
 * the right leaves the strip left of it, a sheet from the bottom the strip
 * above it; none, or one that covers it all, leaves the whole canvas. */
export function visibleCanvasRect(
  width: number,
  height: number,
  overlay: CanvasRect | null,
): CanvasRect {
  const whole = { x: 0, y: 0, width, height };
  if (overlay === null) return whole;
  if (overlay.x > 0 && overlay.x < width) return { x: 0, y: 0, width: overlay.x, height };
  if (overlay.y > 0 && overlay.y < height) return { x: 0, y: 0, width, height: overlay.y };
  return whole;
}

/** The viewport that shows `box` (map content pixels) inside `visible`:
 * `"if-hidden"` keeps the viewport when the box is already in view, `margin`
 * pixels in from each edge; otherwise, and always with `"center"`, the box
 * is centred in `visible`. `"center"` also zooms in to at least
 * `minScale`. The scale never changes otherwise. */
export function revealViewport(
  viewport: MindMapViewport,
  box: CanvasRect,
  visible: CanvasRect,
  mode: "if-hidden" | "center",
  margin = 24,
  minScale = 0.85,
): MindMapViewport {
  const scale = mode === "center" ? Math.max(viewport.scale, minScale) : viewport.scale;
  if (mode === "if-hidden") {
    const left = viewport.x + box.x * scale;
    const top = viewport.y + box.y * scale;
    const right = left + box.width * scale;
    const bottom = top + box.height * scale;
    if (
      left >= visible.x + margin &&
      top >= visible.y + margin &&
      right <= visible.x + visible.width - margin &&
      bottom <= visible.y + visible.height - margin
    ) {
      return viewport;
    }
  }
  return {
    scale,
    x: visible.x + visible.width / 2 - (box.x + box.width / 2) * scale,
    y: visible.y + visible.height / 2 - (box.y + box.height / 2) * scale,
  };
}

/** The cross-cutting relation arcs to draw: every one when asked for all,
 * else only those into or out of the node in focus (hovered or selected),
 * and none with nothing in focus. */
export function focusedRelationEdges<T extends { sourceId: string; targetId: string }>(
  edges: readonly T[],
  focusId: string | null,
  showAll: boolean,
): readonly T[] {
  if (showAll) return edges;
  if (focusId === null) return [];
  return edges.filter((edge) => edge.sourceId === focusId || edge.targetId === focusId);
}
