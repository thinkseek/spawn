import type { MindMapViewport } from "./viewport.ts";

export interface CanvasRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export function visibleCanvasRect(width: number, height: number, overlay: CanvasRect | null): CanvasRect {
  if (overlay !== null) {
    if (overlay.x > 0 && overlay.x < width) return { x: 0, y: 0, width: overlay.x, height };
    if (overlay.y > 0 && overlay.y < height) return { x: 0, y: 0, width, height: overlay.y };
  }
  return { x: 0, y: 0, width, height };
}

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
    if (
      left >= visible.x + margin &&
      top >= visible.y + margin &&
      left + box.width * scale <= visible.x + visible.width - margin &&
      top + box.height * scale <= visible.y + visible.height - margin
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

export function focusedRelationEdges<T extends { sourceId: string; targetId: string }>(
  edges: readonly T[],
  focusId: string | null,
  showAll: boolean,
): readonly T[] {
  if (showAll) return edges;
  if (focusId === null) return [];
  return edges.filter((e) => e.sourceId === focusId || e.targetId === focusId);
}
