// Canvas pan/zoom viewport math and the pointer-gesture state machine.

/** The mind map canvas's pan and zoom: the content's top-left corner sits at
 * `(x, y)` canvas pixels and is drawn at `scale`. */
export interface MindMapViewport {
  x: number;
  y: number;
  scale: number;
}

/** A point in canvas pixels, from the canvas's top-left corner. */
export interface CanvasPoint {
  x: number;
  y: number;
}

export const MIND_MAP_MIN_ZOOM = 0.28;
export const MIND_MAP_MAX_ZOOM = 1.9;

function clampZoom(scale: number): number {
  return Math.min(MIND_MAP_MAX_ZOOM, Math.max(MIND_MAP_MIN_ZOOM, scale));
}

/** Every pan and zoom is this one move: the content point under `from` ends
 * up under `to`, drawn at `scale` (kept within the zoom limits). A drag keeps
 * the scale, a wheel or button zoom has `from` equal to `to`, and a pinch
 * does both at once. */
export function moveViewport(
  origin: MindMapViewport,
  from: CanvasPoint,
  to: CanvasPoint,
  scale: number,
): MindMapViewport {
  const next = clampZoom(scale);
  const ratio = next / origin.scale;
  return {
    x: to.x - (from.x - origin.x) * ratio,
    y: to.y - (from.y - origin.y) * ratio,
    scale: next,
  };
}

/** How much one wheel event zooms: in proportion to its delta, so a
 * trackpad's stream of small deltas zooms smoothly where a fixed step per
 * event would leap, and a mouse notch (100 px) zooms about 15% in or 13% out.
 * A trackpad pinch arrives as small wheel deltas with `ctrlKey`: ten times as
 * sensitive. (d3-zoom's constants.) */
export function wheelZoomFactor(deltaY: number, deltaMode: number, ctrlKey: boolean): number {
  const perUnit = deltaMode === 1 ? 0.05 : deltaMode === 2 ? 1 : 0.002;
  return 2 ** (-deltaY * perUnit * (ctrlKey ? 10 : 1));
}

export type PointerDevice = "mouse" | "touch" | "pen";

/** A pointer on the page: which one, its device, and where it is in client
 * (viewport) pixels. */
export interface CanvasPointer {
  id: number;
  device: PointerDevice;
  x: number;
  y: number;
}

export type CanvasPointers = readonly [CanvasPointer, ...CanvasPointer[]];

/** The map as a gesture finds it: the viewport, and where the canvas's
 * top-left corner is on the page, in client pixels. */
export interface CanvasView {
  viewport: MindMapViewport;
  corner: CanvasPoint;
}

/** Where pointers took hold of the map: the viewport then, and the centre
 * (in canvas pixels) and spread of the first two pointers then. */
export interface CanvasHold {
  viewport: MindMapViewport;
  center: CanvasPoint;
  spread: number;
}

/** Pointers that hold the map. The content under the centre of the first
 * two follows that centre, and two pointers zoom by how far apart they are
 * now, compared with when they took hold (`hold`). A third is carried along.
 * Every step is measured from the hold, so a zoom held at a limit, two
 * fingers moving one after the other, or a spread passing through zero
 * loses nothing. `view` is the map as this gesture last left it: if the map
 * has changed since (a wheel, Fit, a zoom button, a refit, the canvas moving
 * on the page, another device), the pointers take hold of it again as it is. */
export interface CanvasGrip {
  pointers: CanvasPointers;
  hold: CanvasHold;
  view: CanvasView;
}

/** What one device's pointers are doing on the canvas. */
export type CanvasGesture =
  | { kind: "idle" }
  /** One pointer is down and has not moved past the tap slop from where it
   * went down (`from`). So far it is a click, and the browser delivers it
   * where it would anyway. */
  | { kind: "press"; pointer: CanvasPointer; from: CanvasPoint }
  /** A second pointer landed: the pointers hold the map but have not moved
   * it, so they take it from no other device yet. */
  | ({ kind: "still" } & CanvasGrip)
  /** The pointers move the map. */
  | ({ kind: "move" } & CanvasGrip);

/** The canvas's gestures, one per device: mouse, pen and touch. A device's
 * press or still pointers never disturb another's gesture, and at most one
 * device moves the map: the one that started moving it last. */
export type CanvasGestures = Readonly<Record<PointerDevice, CanvasGesture>>;

export const NO_GESTURES: CanvasGestures = { mouse: { kind: "idle" }, touch: { kind: "idle" }, pen: { kind: "idle" } };

/** How far a pointer moves before a press becomes a drag: a finger or a pen
 * wobbles more than a mouse, and a tap within it must still select its card. */
export const TAP_SLOP: Record<PointerDevice, number> = { mouse: 3, touch: 10, pen: 10 };

type GripGesture = Extract<CanvasGesture, CanvasGrip>;

function sameView(a: CanvasView, b: CanvasView): boolean {
  return (
    a.viewport.x === b.viewport.x &&
    a.viewport.y === b.viewport.y &&
    a.viewport.scale === b.viewport.scale &&
    a.corner.x === b.corner.x &&
    a.corner.y === b.corner.y
  );
}

function press(pointer: CanvasPointer): CanvasGesture {
  return { kind: "press", pointer, from: { x: pointer.x, y: pointer.y } };
}

function pointerSpan([a, b]: CanvasPointers, corner: CanvasPoint): { center: CanvasPoint; spread: number } {
  if (!b) return { center: { x: a.x - corner.x, y: a.y - corner.y }, spread: 0 };
  return {
    center: { x: (a.x + b.x) / 2 - corner.x, y: (a.y + b.y) / 2 - corner.y },
    spread: Math.hypot(b.x - a.x, b.y - a.y),
  };
}

/** The pointers take hold of the map as `view` shows it, where they are. */
function takeHold(kind: GripGesture["kind"], pointers: CanvasPointers, view: CanvasView): GripGesture {
  const { center, spread } = pointerSpan(pointers, view.corner);
  return { kind, pointers, hold: { viewport: view.viewport, center, spread }, view };
}

/** If `device` moves the map, any other device's move ends: its pointers do
 * nothing more until they press again. Presses and still pointers stay. */
function movesAlone(gestures: CanvasGestures, device: PointerDevice): CanvasGestures {
  if (gestures[device].kind !== "move") return gestures;
  const next = { ...gestures };
  for (const other of Object.keys(next) as PointerDevice[]) {
    if (other !== device && next[other].kind === "move") next[other] = { kind: "idle" };
  }
  return next;
}

/** A pointer went down on the canvas. A primary pointer is a new press; if
 * its device's gesture was still going, that gesture's release was never
 * seen. Another pointer of a device that is already pressing or holding the
 * map joins it, and all its pointers take hold of the map where they are:
 * still after a press, moving if they were. A landing moves nothing. */
export function gesturePointerDown(
  gestures: CanvasGestures,
  pointer: CanvasPointer,
  primary: boolean,
  view: CanvasView,
): CanvasGestures {
  const gesture = gestures[pointer.device];
  const next: CanvasGesture =
    primary || gesture.kind === "idle"
      ? press(pointer)
      : gesture.kind === "press"
        ? takeHold("still", [gesture.pointer, pointer], view)
        : takeHold(gesture.kind, [...gesture.pointers, pointer], view);
  return { ...gestures, [pointer.device]: next };
}

function step(
  gesture: CanvasGesture,
  pointer: CanvasPointer,
  view: CanvasView,
): { gesture: CanvasGesture; viewport: MindMapViewport | null } {
  switch (gesture.kind) {
    case "idle":
      return { gesture, viewport: null };
    case "press": {
      if (pointer.id !== gesture.pointer.id) return { gesture, viewport: null };
      const { from } = gesture;
      if (Math.hypot(pointer.x - from.x, pointer.y - from.y) < TAP_SLOP[pointer.device]) {
        return { gesture: { ...gesture, pointer }, viewport: null };
      }
      // Past the slop: a drag that holds the map where the pointer went down,
      // so it moves the map exactly as far as the pointer has moved.
      return step(takeHold("still", [{ ...pointer, ...from }], view), pointer, view);
    }
    case "still":
    case "move": {
      const index = gesture.pointers.findIndex((held) => held.id === pointer.id);
      if (index < 0) return { gesture, viewport: null };
      const was = gesture.pointers[index];
      const [first, ...rest] = gesture.pointers.map((held) => (held.id === pointer.id ? pointer : held));
      const pointers: CanvasPointers = [first, ...rest];
      // The map moves only when one of the first two pointers moves: a third
      // is carried along, and an event that moves no pointer (a change of
      // pressure) moves nothing.
      if (index > 1 || (was.x === pointer.x && was.y === pointer.y)) {
        return { gesture: { ...gesture, pointers }, viewport: null };
      }
      // Take hold of the map again, as it is and where the pointers were, and
      // apply this move from there: when something else moved the map since
      // this gesture did, or when two pointers took hold at one point, which
      // gives no spread to pinch from.
      const regrip = !sameView(view, gesture.view) || (gesture.pointers.length > 1 && gesture.hold.spread === 0);
      const { hold } = regrip ? takeHold(gesture.kind, gesture.pointers, view) : gesture;
      const { center, spread } = pointerSpan(pointers, view.corner);
      const scale = hold.spread > 0 ? (hold.viewport.scale * spread) / hold.spread : hold.viewport.scale;
      const viewport = moveViewport(hold.viewport, hold.center, center, scale);
      return { gesture: { kind: "move", pointers, hold, view: { viewport, corner: view.corner } }, viewport };
    }
  }
}

/** A pointer moved: the gestures after it, and where the map goes if it
 * moves. Pointers that start moving the map take it from any other device. */
export function gesturePointerMove(
  gestures: CanvasGestures,
  pointer: CanvasPointer,
  view: CanvasView,
): { gestures: CanvasGestures; viewport: MindMapViewport | null } {
  const { gesture, viewport } = step(gestures[pointer.device], pointer, view);
  return { gestures: movesAlone({ ...gestures, [pointer.device]: gesture }, pointer.device), viewport };
}

function release(gesture: CanvasGesture, pointerId: number, view: CanvasView): CanvasGesture {
  switch (gesture.kind) {
    case "idle":
      return gesture;
    case "press":
      return gesture.pointer.id === pointerId ? { kind: "idle" } : gesture;
    case "still":
    case "move": {
      if (!gesture.pointers.some((held) => held.id === pointerId)) return gesture;
      const [first, ...rest] = gesture.pointers.filter((held) => held.id !== pointerId);
      return first ? takeHold(gesture.kind, [first, ...rest], view) : { kind: "idle" };
    }
  }
}

/** A pointer went up or was cancelled. Its device's other pointers take
 * hold of the map again, where they are. */
export function gesturePointerUp(gestures: CanvasGestures, pointer: CanvasPointer, view: CanvasView): CanvasGestures {
  return { ...gestures, [pointer.device]: release(gestures[pointer.device], pointer.id, view) };
}

/** A device's gesture is over without a release: its pointer pressed again
 * somewhere else, or the page lost focus, so the release was missed; or the
 * control it pressed left the page. */
export function gestureEnd(gestures: CanvasGestures, device: PointerDevice): CanvasGestures {
  return gestures[device].kind === "idle" ? gestures : { ...gestures, [device]: { kind: "idle" } };
}

/** What `Esc` does on the mind map: close the floating inspector first, then
 * leave fullscreen. Another layer that already handled the key (a modal, a
 * cleared search) wins, so the map never steals its `Esc`. */
export type MindMapEscapeAction = "close_inspector" | "exit_fullscreen" | "none";

export function mindMapEscapeAction(state: {
  fullscreen: boolean;
  inspectorOpen: boolean;
  handledElsewhere: boolean;
}): MindMapEscapeAction {
  if (!state.fullscreen || state.handledElsewhere) return "none";
  return state.inspectorOpen ? "close_inspector" : "exit_fullscreen";
}
