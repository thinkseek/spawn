export interface SelectionRect {
  readonly top: number;
  readonly bottom: number;
  readonly left: number;
  readonly width: number;
}

export interface SelectionPlacement {
  readonly top: number;
  readonly left: number;
  readonly below: boolean;
}

const FLIP_BELOW_TOP_PX = 48;
const PILL_GAP_PX = 8;
const EDGE_MARGIN_PX = 120;

/**
 * Computes viewport-fixed coordinates for the selection toolbar pill:
 * centered above the selection, flipped below when too close to the top edge,
 * and clamped horizontally inside the viewport margins.
 */
export function selectionPillAt(
  rect: SelectionRect,
  viewportWidth: number,
): SelectionPlacement {
  const below = rect.top < FLIP_BELOW_TOP_PX;
  const center = rect.left + rect.width / 2;
  const maxLeft = Math.max(EDGE_MARGIN_PX, viewportWidth - EDGE_MARGIN_PX);
  const left = Math.min(Math.max(center, EDGE_MARGIN_PX), maxLeft);
  return {
    top: below ? rect.bottom + PILL_GAP_PX : rect.top - PILL_GAP_PX,
    left,
    below,
  };
}
