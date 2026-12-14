// Canvas pan/zoom viewport math and pointer-gesture state machine.

export interface MindMapViewport {
  x: number;
  y: number;
  scale: number;
}
export interface CanvasPoint {
  x: number;
  y: number;
}

export const MIND_MAP_MIN_ZOOM = 0.28;
export const MIND_MAP_MAX_ZOOM = 1.9;

const clampZoom = (scale: number): number =>
  Math.min(MIND_MAP_MAX_ZOOM, Math.max(MIND_MAP_MIN_ZOOM, scale));

export function moveViewport(
  origin: MindMapViewport,
  from: CanvasPoint,
  to: CanvasPoint,
  scale: number,
): MindMapViewport {
  const next = clampZoom(scale);
  const ratio = next / origin.scale;
  return { x: to.x - (from.x - origin.x) * ratio, y: to.y - (from.y - origin.y) * ratio, scale: next };
}

export const wheelZoomFactor = (deltaY: number, deltaMode: number, ctrlKey: boolean): number =>
  2 ** (-deltaY * (deltaMode === 1 ? 0.05 : deltaMode === 2 ? 1 : 0.002) * (ctrlKey ? 10 : 1));

export type PointerDevice = "mouse" | "touch" | "pen";
export interface CanvasPointer {
  id: number;
  device: PointerDevice;
  x: number;
  y: number;
}
export type CanvasPointers = readonly [CanvasPointer, ...CanvasPointer[]];
export interface CanvasView {
  viewport: MindMapViewport;
  corner: CanvasPoint;
}
export interface CanvasHold {
  viewport: MindMapViewport;
  center: CanvasPoint;
  spread: number;
}
export interface CanvasGrip {
  pointers: CanvasPointers;
  hold: CanvasHold;
  view: CanvasView;
}
export type CanvasGesture =
  | { kind: "idle" }
  | { kind: "press"; pointer: CanvasPointer; from: CanvasPoint }
  | ({ kind: "still" } & CanvasGrip)
  | ({ kind: "move" } & CanvasGrip);
export type CanvasGestures = Readonly<Record<PointerDevice, CanvasGesture>>;

export const NO_GESTURES: CanvasGestures = {
  mouse: { kind: "idle" },
  touch: { kind: "idle" },
  pen: { kind: "idle" },
};
export const TAP_SLOP: Record<PointerDevice, number> = { mouse: 3, touch: 10, pen: 10 };

type GripGesture = Extract<CanvasGesture, CanvasGrip>;

const sameView = (a: CanvasView, b: CanvasView): boolean =>
  a.viewport.x === b.viewport.x &&
  a.viewport.y === b.viewport.y &&
  a.viewport.scale === b.viewport.scale &&
  a.corner.x === b.corner.x &&
  a.corner.y === b.corner.y;

const press = (pointer: CanvasPointer): CanvasGesture => ({
  kind: "press",
  pointer,
  from: { x: pointer.x, y: pointer.y },
});

function pointerSpan(
  [a, b]: CanvasPointers,
  corner: CanvasPoint,
): { center: CanvasPoint; spread: number } {
  if (!b) return { center: { x: a.x - corner.x, y: a.y - corner.y }, spread: 0 };
  return {
    center: { x: (a.x + b.x) / 2 - corner.x, y: (a.y + b.y) / 2 - corner.y },
    spread: Math.hypot(b.x - a.x, b.y - a.y),
  };
}

function takeHold(
  kind: GripGesture["kind"],
  pointers: CanvasPointers,
  view: CanvasView,
): GripGesture {
  const { center, spread } = pointerSpan(pointers, view.corner);
  return { kind, pointers, hold: { viewport: view.viewport, center, spread }, view };
}

function movesAlone(gestures: CanvasGestures, device: PointerDevice): CanvasGestures {
  if (gestures[device].kind !== "move") return gestures;
  const next = { ...gestures };
  for (const other of Object.keys(next) as PointerDevice[]) {
    if (other !== device && next[other].kind === "move") next[other] = { kind: "idle" };
  }
  return next;
}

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
  if (gesture.kind === "idle") return { gesture, viewport: null };
  if (gesture.kind === "press") {
    if (pointer.id !== gesture.pointer.id) return { gesture, viewport: null };
    const { from } = gesture;
    if (Math.hypot(pointer.x - from.x, pointer.y - from.y) < TAP_SLOP[pointer.device])
      return { gesture: { ...gesture, pointer }, viewport: null };
    return step(takeHold("still", [{ ...pointer, ...from }], view), pointer, view);
  }
  const index = gesture.pointers.findIndex((h) => h.id === pointer.id);
  if (index < 0) return { gesture, viewport: null };
  const was = gesture.pointers[index];
  const [first, ...rest] = gesture.pointers.map((h) => (h.id === pointer.id ? pointer : h));
  const pointers: CanvasPointers = [first, ...rest];
  if (index > 1 || (was.x === pointer.x && was.y === pointer.y))
    return { gesture: { ...gesture, pointers }, viewport: null };
  const regrip =
    !sameView(view, gesture.view) || (gesture.pointers.length > 1 && gesture.hold.spread === 0);
  const { hold } = regrip ? takeHold(gesture.kind, gesture.pointers, view) : gesture;
  const { center, spread } = pointerSpan(pointers, view.corner);
  const scale = hold.spread > 0 ? (hold.viewport.scale * spread) / hold.spread : hold.viewport.scale;
  const viewport = moveViewport(hold.viewport, hold.center, center, scale);
  return {
    gesture: { kind: "move", pointers, hold, view: { viewport, corner: view.corner } },
    viewport,
  };
}

export function gesturePointerMove(
  gestures: CanvasGestures,
  pointer: CanvasPointer,
  view: CanvasView,
): { gestures: CanvasGestures; viewport: MindMapViewport | null } {
  const { gesture, viewport } = step(gestures[pointer.device], pointer, view);
  return { gestures: movesAlone({ ...gestures, [pointer.device]: gesture }, pointer.device), viewport };
}

function release(gesture: CanvasGesture, pointerId: number, view: CanvasView): CanvasGesture {
  if (gesture.kind === "idle") return gesture;
  if (gesture.kind === "press")
    return gesture.pointer.id === pointerId ? { kind: "idle" } : gesture;
  if (!gesture.pointers.some((h) => h.id === pointerId)) return gesture;
  const [first, ...rest] = gesture.pointers.filter((h) => h.id !== pointerId);
  return first ? takeHold(gesture.kind, [first, ...rest], view) : { kind: "idle" };
}

export const gesturePointerUp = (
  gestures: CanvasGestures,
  pointer: CanvasPointer,
  view: CanvasView,
): CanvasGestures => ({
  ...gestures,
  [pointer.device]: release(gestures[pointer.device], pointer.id, view),
});

export const gestureEnd = (gestures: CanvasGestures, device: PointerDevice): CanvasGestures =>
  gestures[device].kind === "idle" ? gestures : { ...gestures, [device]: { kind: "idle" } };

export type MindMapEscapeAction = "close_inspector" | "exit_fullscreen" | "none";

export const mindMapEscapeAction = (state: {
  fullscreen: boolean;
  inspectorOpen: boolean;
  handledElsewhere: boolean;
}): MindMapEscapeAction =>
  !state.fullscreen || state.handledElsewhere
    ? "none"
    : state.inspectorOpen
      ? "close_inspector"
      : "exit_fullscreen";
