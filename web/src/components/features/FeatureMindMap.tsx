import {
  ChevronDown,
  ChevronRight,
  ChevronsDownUp,
  ChevronsUpDown,
  CircleDashed,
  Crosshair,
  FileCode,
  FlaskConical,
  Link2,
  Network,
  Maximize2,
  Minimize2,
  Minus,
  OctagonAlert,
  Plus,
  ScanSearch,
  Search,
  X,
} from "lucide-react";
import type { ReactNode } from "react";
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { formatSpeedup, type FeatureAbRollup } from "../../abExperiments";
import type {
  FeatureLocale,
  FeatureMission,
  FeatureTruthKind,
  IntentClause,
  RelationKind,
  SingleTruthCounts,
} from "../../features";
import {
  CHAIN_TIER_LABEL,
  FEATURE_TRUTH_KINDS,
  PRIORITY_BAND_STYLE,
  RELATION_KINDS,
  STATE_INFO,
  TRUTH_INFO,
  featureKindLabel,
  featureSummary,
  featureTruthDetail,
  featureTruthLabel,
  missionText,
  objectiveName,
  relationLabel,
} from "../../features";
import type {
  CanvasGestures,
  CanvasPoint,
  CanvasPointer,
  CanvasView,
  FeatureMindMapTree,
  GraphGroupingMode,
  MindMapLayout,
  MindMapRelationEdge,
  MindMapViewport,
  PointerDevice,
  PositionedMindMapNode,
  RelationIndex,
} from "../../featuresGraph";
import {
  MIND_MAP_MIN_ZOOM,
  NO_GESTURES,
  RELATION_META,
  allBranchIds,
  ancestorsOf,
  defaultExpandedIds,
  gestureEnd,
  gesturePointerDown,
  gesturePointerMove,
  gesturePointerUp,
  isHierarchyRedundantRelation,
  layoutMindMap,
  mindMapGraphIdentity,
  mindMapNodeTitle,
  moveViewport,
  prepareVisibleRelationEdges,
  reconcileExpandedIds,
  revealViewport,
  selectVisibleRelationLabels,
  shouldAutoFitOnInspectorToggle,
  shouldAutoFitOnRefresh,
  summarizeFeatureLinks,
  visibleCanvasRect,
  wheelZoomFactor,
} from "../../featuresGraph";
import { FOCUS_RING, chip, cx, tr, useLocale } from "../ui";

export interface FeatureMindMapProps {
  mission: FeatureMission;
  tree: FeatureMindMapTree;
  relationIndex: RelationIndex;
  groupingMode: GraphGroupingMode;
  onGroupingModeChange: (mode: GraphGroupingMode) => void;
  selectedNodeId: string | null;
  onSelectNode: (nodeId: string | null) => void;
  /** Incrementing request token to center the canvas on `selectedNodeId`. */
  focusTrigger: number;
  /** Whether the map fills the whole browser viewport. */
  fullscreen: boolean;
  onToggleFullscreen: () => void;
  /** A floating layer over the canvas (the fullscreen inspector drawer): it
   * covers the canvas without shrinking it. */
  canvasOverlay?: ReactNode;
  fullscreenDetailsButton?: ReactNode;
  intentClause?: IntentClause | null;
  intentMatchedIds?: ReadonlySet<string> | null;
  onClearIntentFilter?: () => void;
  abByFeature?: ReadonlyMap<string, FeatureAbRollup>;
}

function canvasPoint(rect: DOMRect, event: { clientX: number; clientY: number }): CanvasPoint {
  return { x: event.clientX - rect.left, y: event.clientY - rect.top };
}

function canvasPointer(event: Pick<PointerEvent, "pointerId" | "pointerType" | "clientX" | "clientY">): CanvasPointer {
  const device = event.pointerType === "mouse" || event.pointerType === "pen" ? event.pointerType : "touch";
  return { id: event.pointerId, device, x: event.clientX, y: event.clientY };
}

function canvasView(rect: DOMRect, viewport: MindMapViewport): CanvasView {
  return { viewport, corner: { x: rect.left, y: rect.top } };
}

// What a press on the map can click: a card or one of its buttons.
const CONTROLS = "button, input, a, [data-mindmap-node='true']";

/** Interactive Mind-Map canvas: drag (from anywhere, cards included) or
 * pinch with mouse, touch or pen, wheel/button zoom, expand/collapse
 * branches, live search with ancestor auto-expansion, and curved directed
 * typed-relation overlay edges. */
export function FeatureMindMap({
  mission,
  tree,
  relationIndex,
  groupingMode,
  onGroupingModeChange,
  selectedNodeId,
  onSelectNode,
  focusTrigger,
  fullscreen,
  onToggleFullscreen,
  canvasOverlay,
  fullscreenDetailsButton = null,
  intentClause = null,
  intentMatchedIds = null,
  onClearIntentFilter,
  abByFeature,
}: FeatureMindMapProps) {
  const { locale } = useLocale();
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const sceneRef = useRef<HTMLDivElement | null>(null);
  const gridRef = useRef<HTMLDivElement | null>(null);
  const canvasRectRef = useRef<DOMRect | null>(null);
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => {
    const init = defaultExpandedIds(tree);
    if (selectedNodeId && tree.nodes[selectedNodeId]) {
      for (const id of ancestorsOf(tree, selectedNodeId)) init.add(id);
    }
    return init;
  });
  const [searchQuery, setSearchQuery] = useState("");
  const [activeRelations, setActiveRelations] = useState<Set<RelationKind>>(
    () => new Set<RelationKind>(RELATION_KINDS),
  );
  // Cross-cutting arcs: only the focused node's, unless all are asked for.
  const [showAllRelations, setShowAllRelations] = useState(false);
  const [hoveredNodeId, setHoveredNodeId] = useState<string | null>(null);
  const [truthHighlight, setTruthHighlight] = useState<FeatureTruthKind | null>(null);
  // The viewport renders from state; event handlers compute from the ref,
  // which `setViewport` keeps equal to the latest value set.
  const [transform, setTransform] = useState<MindMapViewport>({ x: 24, y: 24, scale: 1 });
  const transformRef = useRef<MindMapViewport>(transform);
  const [dragging, setDragging] = useState(false);
  const [animating, setAnimating] = useState(false);
  const animTimerRef = useRef<number | null>(null);
  const gesturesRef = useRef<CanvasGestures>(NO_GESTURES);
  const gestureFrameRef = useRef<number | null>(null);
  const gestureCommitTimerRef = useRef<number | null>(null);
  // What each pointer that is down pressed: a control, or the canvas.
  const pressTargetsRef = useRef(new Map<number, Element>());
  // The click that ends a drag is not a click on what the drag began on: each
  // pointer whose drag ended, until that pointer presses again.
  const swallowPointersRef = useRef(new Set<number>());

  const stopAnimating = useCallback(() => {
    if (animTimerRef.current !== null) {
      window.clearTimeout(animTimerRef.current);
      animTimerRef.current = null;
    }
    setAnimating(false);
  }, []);

  useEffect(() => () => stopAnimating(), [stopAnimating]);

  const paintViewport = useCallback((next: MindMapViewport) => {
    transformRef.current = next;
    if (sceneRef.current) {
      sceneRef.current.style.transform = `translate(${next.x}px, ${next.y}px) scale(${next.scale})`;
    }
    if (gridRef.current) gridRef.current.style.transform = `translate(${next.x % 20}px, ${next.y % 20}px)`;
  }, []);

  const setViewport = useCallback((next: MindMapViewport) => {
    paintViewport(next);
    setTransform(next);
  }, [paintViewport]);

  const queueGestureViewport = useCallback((next: MindMapViewport) => {
    transformRef.current = next;
    if (gestureFrameRef.current !== null) return;
    gestureFrameRef.current = window.requestAnimationFrame(() => {
      gestureFrameRef.current = null;
      paintViewport(transformRef.current);
    });
  }, [paintViewport]);

  const commitGestureViewport = useCallback(() => {
    if (gestureFrameRef.current !== null) {
      window.cancelAnimationFrame(gestureFrameRef.current);
      gestureFrameRef.current = null;
    }
    if (gestureCommitTimerRef.current !== null) {
      window.clearTimeout(gestureCommitTimerRef.current);
      gestureCommitTimerRef.current = null;
    }
    const next = transformRef.current;
    paintViewport(next);
    setTransform(next);
  }, [paintViewport]);

  useEffect(() => () => {
    if (gestureFrameRef.current !== null) window.cancelAnimationFrame(gestureFrameRef.current);
    if (gestureCommitTimerRef.current !== null) window.clearTimeout(gestureCommitTimerRef.current);
  }, []);

  const animateViewport = useCallback(
    (next: MindMapViewport) => {
      if (animTimerRef.current !== null) window.clearTimeout(animTimerRef.current);
      setAnimating(true);
      setViewport(next);
      animTimerRef.current = window.setTimeout(() => {
        animTimerRef.current = null;
        setAnimating(false);
      }, 210);
    },
    [setViewport],
  );

  const graphIdentity = mindMapGraphIdentity(mission, tree);
  const prevGraphIdentityRef = useRef<string | null>(graphIdentity);
  const userTransformedRef = useRef(focusTrigger > 0 && selectedNodeId !== null);
  const [fitRequest, setFitRequest] = useState(() => (focusTrigger > 0 && selectedNodeId ? 0 : 1));

  // Preserve expansion, search, and zoom/pan across live poll/data refreshes of
  // the same graph; reset only when graph identity genuinely changes (mission,
  // grouping mode, or mapping source/path).
  useEffect(() => {
    const prevId = prevGraphIdentityRef.current;
    if (shouldAutoFitOnRefresh(prevId, graphIdentity)) {
      prevGraphIdentityRef.current = graphIdentity;
      userTransformedRef.current = false;
      setExpandedIds(defaultExpandedIds(tree));
      setSearchQuery("");
      setTruthHighlight(null);
      setFitRequest((n) => n + 1);
      return;
    }
    setExpandedIds((prev) => {
      const next = reconcileExpandedIds(prev, tree, prevId, graphIdentity);
      return next === prev ? prev : next;
    });
  }, [graphIdentity, tree]);

  // Whenever a node is selected (e.g., jumped to from Inspector), ensure all
  // ancestors are expanded so the target node is guaranteed visible.
  useEffect(() => {
    if (!selectedNodeId || !tree.nodes[selectedNodeId]) return;
    const needed = ancestorsOf(tree, selectedNodeId);
    if (needed.length === 0) return;
    setExpandedIds((prev) => {
      if (needed.every((id) => prev.has(id))) return prev;
      const next = new Set(prev);
      for (const id of needed) next.add(id);
      return next;
    });
  }, [selectedNodeId, tree]);

  const [portrait, setPortrait] = useState(false);
  const layout = useMemo(
    () =>
      layoutMindMap(tree, {
        portrait,
        expandedIds,
        searchQuery,
        highlightIds: intentMatchedIds,
        activeRelationKinds: activeRelations,
        relationIndex,
      }),
    [tree, expandedIds, searchQuery, intentMatchedIds, activeRelations, relationIndex, portrait],
  );

  // Fit the cards within the unobstructed safe area between the floating HUDs.
  const { bounds } = layout;
  const layoutSizeRef = useRef(bounds);
  layoutSizeRef.current = showAllRelations ? { ...bounds, width: layout.width - bounds.x } : bounds;
  const portraitExpandedRef = useRef(false);
  portraitExpandedRef.current = expandedIds.size > 1;
  const layoutModeKey = `${portrait ? "p" : "l"}:${expandedIds.size <= 1 ? "folded" : "open"}`;
  const fitToView = useCallback(
    (animate = false) => {
      const el = viewportRef.current;
      if (!el) return;
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
      const isPortrait = rect.width < rect.height * 1.35;
      setPortrait(isPortrait);
      const { x: left, y: top, width, height } = layoutSizeRef.current;
      const topHud = el.querySelector("[data-mindmap-top-hud]")?.clientHeight ?? 0;
      const bottomHud = floatingBottomHudHeight(el);
      const topPad = topHud + 12;
      const bottomPad = bottomHud + 20;
      const sidePad = 16;
      const availW = Math.max(120, rect.width - sidePad * 2);
      const availH = Math.max(120, rect.height - topPad - bottomPad);
      const scaleX = availW / Math.max(width, 1);
      const scaleY = availH / Math.max(height, 1);
      // On tall expanded portrait trees, avoid shrinking cards to ants: keep a
      // readable minimum scale and top-align so the opened branch stays crisp.
      const portraitReadableFloor =
        isPortrait && portraitExpandedRef.current
          ? Math.min(scaleX, 0.64)
          : isPortrait
            ? Math.min(scaleX, 0.50)
            : MIND_MAP_MIN_ZOOM;
      const rawScale = Math.min(1.25, scaleX, Math.max(scaleY, portraitReadableFloor));
      const scale = Math.max(MIND_MAP_MIN_ZOOM, rawScale);
      const x = sidePad + Math.max(0, (availW - width * scale) / 2) - left * scale;
      const y = topPad + Math.max(0, (availH - height * scale) / 2) - top * scale;
      if (animate) animateViewport({ x, y, scale });
      else setViewport({ x, y, scale });
    },
    [animateViewport, setViewport],
  );

  const handleFitClick = useCallback(() => {
    userTransformedRef.current = false;
    fitToView(true);
  }, [fitToView]);

  // Entering or leaving fullscreen is an explicit request to see the whole map.
  const prevFullscreenRef = useRef(fullscreen);
  useEffect(() => {
    if (prevFullscreenRef.current === fullscreen) return;
    prevFullscreenRef.current = fullscreen;
    userTransformedRef.current = false;
    setFitRequest((n) => n + 1);
  }, [fullscreen]);

  // Refit on resize unless the user has zoomed or panned by hand.
  useEffect(() => {
    const el = viewportRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    let raf = 0;
    let last = { width: 0, height: 0 };
    const observer = new ResizeObserver((entries) => {
      canvasRectRef.current = el.getBoundingClientRect();
      const box = entries[0]?.contentRect;
      if (!box) return;
      if (Math.abs(box.width - last.width) < 1 && Math.abs(box.height - last.height) < 1) return;
      last = { width: box.width, height: box.height };
      if (!shouldAutoFitOnInspectorToggle(userTransformedRef.current)) return;
      window.cancelAnimationFrame(raf);
      raf = window.requestAnimationFrame(() => {
        if (!userTransformedRef.current) fitToView();
      });
    });
    observer.observe(el);
    return () => {
      observer.disconnect();
      window.cancelAnimationFrame(raf);
    };
  }, [fitToView]);

  // Fit on explicit requests and when orientation/overview geometry changes.
  // Manual pan/zoom and focus jumps take priority.
  useEffect(() => {
    if (fitRequest === 0) return;
    const raf = window.requestAnimationFrame(() => {
      if (!userTransformedRef.current) fitToView();
    });
    return () => window.cancelAnimationFrame(raf);
  }, [fitRequest, fitToView, layoutModeKey]);

  // The part of the canvas left unobstructed by both the inspector overlay and
  // the floating canvas HUD controls.
  const visibleRect = useCallback(() => {
    const el = viewportRef.current;
    if (!el) return null;
    const rect = el.getBoundingClientRect();
    const overlay = el.parentElement
      ?.querySelector("[data-mindmap-overlay-drawer='true']")
      ?.getBoundingClientRect();
    const base = visibleCanvasRect(
      rect.width,
      rect.height,
      overlay
        ? { x: overlay.left - rect.left, y: overlay.top - rect.top, width: overlay.width, height: overlay.height }
        : null,
    );
    const topHud = el.querySelector("[data-mindmap-top-hud]")?.clientHeight ?? 0;
    const bottomCovered = Boolean(overlay && overlay.top < rect.bottom - 10 && overlay.left <= rect.left + 10);
    const bottomHud = bottomCovered ? 0 : floatingBottomHudHeight(el);
    const topPad = topHud + 12;
    const bottomPad = bottomHud + 12;
    return {
      x: base.x,
      y: base.y + topPad,
      width: base.width,
      height: Math.max(80, base.height - topPad - bottomPad),
    };
  }, []);

  // A node newly selected (a click on the map) stays in view beside the
  // inspector that opens for it: pan it in at the same zoom if the inspector
  // would cover it, once its card is laid out (a jump expands its branch
  // first). Nothing moves when it is already in view.
  const revealRef = useRef<string | null>(null);
  const lastSelectedRef = useRef(selectedNodeId);
  const lastFocusTriggerRef = useRef(0);
  const nodeMapRef = useRef(layout.nodeMap);
  nodeMapRef.current = layout.nodeMap;

  // Center on focused node when triggered explicitly (e.g. clicking a link in
  // Inspector or Architecture view), one frame after mount/layout so the
  // overlay drawer's real mobile/desktop bounding box is measured cleanly.
  useEffect(() => {
    if (focusTrigger === 0 || !selectedNodeId) return;
    if (focusTrigger === lastFocusTriggerRef.current) return;
    const pos = layout.nodeMap[selectedNodeId];
    if (!pos) return;
    userTransformedRef.current = true;
    revealRef.current = null;
    const raf = window.requestAnimationFrame(() => {
      const latestPos = nodeMapRef.current[selectedNodeId] ?? pos;
      const visible = visibleRect();
      if (!latestPos || !visible) return;
      lastFocusTriggerRef.current = focusTrigger;
      animateViewport(revealViewport(transformRef.current, latestPos, visible, "center"));
    });
    return () => window.cancelAnimationFrame(raf);
  }, [focusTrigger, selectedNodeId, layout.nodeMap, animateViewport, visibleRect]);

  useEffect(() => {
    if (selectedNodeId !== lastSelectedRef.current) {
      lastSelectedRef.current = selectedNodeId;
      revealRef.current =
        focusTrigger > lastFocusTriggerRef.current ? null : selectedNodeId;
    }
    const id = revealRef.current;
    if (id === null || !layout.nodeMap[id]) return;
    const raf = window.requestAnimationFrame(() => {
      if (revealRef.current !== id) return;
      revealRef.current = null;
      const pos = layout.nodeMap[id];
      const visible = visibleRect();
      if (!pos || !visible) return;
      const next = revealViewport(transformRef.current, pos, visible, "if-hidden");
      if (next !== transformRef.current) animateViewport(next);
    });
    return () => window.cancelAnimationFrame(raf);
  }, [focusTrigger, selectedNodeId, layout.nodeMap, animateViewport, visibleRect]);

  const activeFocusId = hoveredNodeId ?? selectedNodeId;

  const visibleRelationEdges = useMemo(
    () => prepareVisibleRelationEdges(tree, layout, activeFocusId, showAllRelations),
    [tree, layout, activeFocusId, showAllRelations],
  );

  const connectedNodeIds = useMemo(() => {
    const set = new Set<string>();
    if (!activeFocusId) return set;
    set.add(activeFocusId);
    for (const edge of layout.relationEdges) {
      if (edge.sourceId === activeFocusId) set.add(edge.targetId);
      if (edge.targetId === activeFocusId) set.add(edge.sourceId);
    }
    for (const edge of visibleRelationEdges) {
      if (edge.sourceId === activeFocusId) set.add(edge.targetId);
      if (edge.targetId === activeFocusId) set.add(edge.sourceId);
    }
    for (const edge of layout.hierarchyEdges) {
      if (edge.sourceId === activeFocusId) set.add(edge.targetId);
      if (edge.targetId === activeFocusId) set.add(edge.sourceId);
    }
    return set;
  }, [activeFocusId, layout.relationEdges, visibleRelationEdges, layout.hierarchyEdges]);

  const toggleExpand = useCallback((nodeId: string) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(nodeId)) {
        next.delete(nodeId);
      } else {
        next.add(nodeId);
      }
      return next;
    });
  }, []);

  const branchIds = useMemo(() => allBranchIds(tree), [tree]);
  const fullyExpanded = useMemo(
    () => [...branchIds].every((id) => expandedIds.has(id)),
    [branchIds, expandedIds],
  );
  // One toggle: everything open, or back to the top-level branches.
  const handleToggleExpandAll = useCallback(() => {
    setExpandedIds(fullyExpanded ? new Set([tree.rootId]) : new Set(branchIds));
    userTransformedRef.current = false;
    setFitRequest((n) => n + 1);
  }, [branchIds, fullyExpanded, tree.rootId]);

  const zoomBy = useCallback(
    (factor: number) => {
      const el = viewportRef.current;
      if (!el) return;
      userTransformedRef.current = true;
      const rect = el.getBoundingClientRect();
      const center = { x: rect.width / 2, y: rect.height / 2 };
      const prev = transformRef.current;
      animateViewport(moveViewport(prev, center, center, prev.scale * factor));
    },
    [animateViewport],
  );

  // Attach a non-passive wheel listener so preventDefault reliably suppresses
  // parent scrolling while zooming the mind map.
  useEffect(() => {
    const el = viewportRef.current;
    if (!el) return;
    const refreshRect = () => {
      canvasRectRef.current = el.getBoundingClientRect();
      return canvasRectRef.current;
    };
    const invalidateRect = () => {
      canvasRectRef.current = null;
    };
    const onWheel = (event: WheelEvent) => {
      event.preventDefault();
      stopAnimating();
      userTransformedRef.current = true;
      const at = canvasPoint(canvasRectRef.current ?? refreshRect(), event);
      const prev = transformRef.current;
      const factor = wheelZoomFactor(event.deltaY, event.deltaMode, event.ctrlKey);
      queueGestureViewport(moveViewport(prev, at, at, prev.scale * factor));
      if (gestureCommitTimerRef.current !== null) window.clearTimeout(gestureCommitTimerRef.current);
      gestureCommitTimerRef.current = window.setTimeout(commitGestureViewport, 90);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    el.addEventListener("pointerenter", refreshRect, { passive: true });
    window.addEventListener("scroll", invalidateRect, true);
    return () => {
      el.removeEventListener("wheel", onWheel);
      el.removeEventListener("pointerenter", refreshRect);
      window.removeEventListener("scroll", invalidateRect, true);
    };
  }, [queueGestureViewport, commitGestureViewport, stopAnimating]);

  // Drag and pinch. The canvas is `touch-action: none`, so a finger reaches
  // it instead of scrolling the page. The page reports every pointer
  // (window listeners, capture phase), so a pointer that leaves the canvas,
  // or whose card leaves the page, is still followed, and a release or a new
  // press elsewhere is seen. What the pointers do is `CanvasGestures`
  // (featuresGraph.ts); here it meets the DOM: capture, clicks, the dragging
  // state, and the viewport.
  const follow = useCallback((canvas: HTMLElement, next: CanvasGestures, pointer?: CanvasPointer) => {
    const before = gesturesRef.current;
    gesturesRef.current = next;
    for (const device of Object.keys(next) as PointerDevice[]) {
      const was = before[device];
      // A drag that ended, released or taken over: its pointers' next clicks
      // are the drag's own.
      if (was.kind === "move" && next[device].kind === "idle") {
        for (const held of was.pointers) swallowPointersRef.current.add(held.id);
      }
    }
    // A pointer that moves the map is captured by the canvas: its release and
    // its click land on the canvas, not on the card it began on, and the
    // cards it passes over do not light up.
    if (pointer) {
      const gesture = next[pointer.device];
      const moving = gesture.kind === "move" && gesture.pointers.some((held) => held.id === pointer.id);
      if (moving && !canvas.hasPointerCapture(pointer.id)) canvas.setPointerCapture(pointer.id);
    }
    setDragging(Object.values(next).some((each) => each.kind === "move"));
  }, []);

  useEffect(() => {
    // The gestures as `device` finds them: a press, or still pointers, one
    // of whose cards or buttons has left the page, is over before a pointer
    // moves or another joins. A gesture that moves the map holds the map.
    const current = (device: PointerDevice) => {
      const gestures = gesturesRef.current;
      const gesture = gestures[device];
      const pressing = gesture.kind === "press" ? [gesture.pointer] : gesture.kind === "still" ? gesture.pointers : [];
      const gone = pressing.some((held) => !pressTargetsRef.current.get(held.id)?.isConnected);
      return gone ? gestureEnd(gestures, device) : gestures;
    };
    const currentView = (canvas: HTMLElement) => {
      const rect = canvasRectRef.current ?? (canvasRectRef.current = canvas.getBoundingClientRect());
      return canvasView(rect, transformRef.current);
    };
    const down = (event: PointerEvent) => {
      const canvas = viewportRef.current;
      if (!canvas) return;
      const pointer = canvasPointer(event);
      const gestures = current(pointer.device);
      const rawTarget = event.target instanceof Element && canvas.contains(event.target) ? event.target : null;
      // Floating HUD pills handle their own clicks without initiating canvas drag.
      if (rawTarget?.closest("[data-mindmap-hud='true']")) return;
      commitGestureViewport();
      canvasRectRef.current = canvas.getBoundingClientRect();
      const target = rawTarget;
      let next: CanvasGestures;
      if (target && event.button === 0) {
        stopAnimating();
        next = gesturePointerDown(gestures, pointer, event.isPrimary, currentView(canvas));
        const control = target.closest(CONTROLS);
        pressTargetsRef.current.set(pointer.id, control ?? canvas);
        const pressed = next[pointer.device];
        // A press on the map itself is held by the canvas, as on main, so its
        // moves arrive even past the window's edge. A press on a card or a
        // button keeps its own click.
        if (pressed.kind === "press" && pressed.pointer === pointer && !control) canvas.setPointerCapture(pointer.id);
      } else {
        // A primary pointer goes down only when its device's earlier
        // pointers are up: a gesture still going missed its release.
        next = event.isPrimary ? gestureEnd(gestures, pointer.device) : gestures;
      }
      follow(canvas, next, pointer);
      swallowPointersRef.current.delete(pointer.id);
    };
    const end = (event: PointerEvent) => {
      const canvas = viewportRef.current;
      const pointer = canvasPointer(event);
      pressTargetsRef.current.delete(pointer.id);
      if (!canvas || gesturesRef.current[pointer.device].kind === "idle") return;
      follow(canvas, gesturePointerUp(gesturesRef.current, pointer, currentView(canvas)), pointer);
      commitGestureViewport();
    };
    const move = (event: PointerEvent) => {
      const canvas = viewportRef.current;
      const pointer = canvasPointer(event);
      if (!canvas || gesturesRef.current[pointer.device].kind === "idle") return;
      // Released where no release reached the page.
      if (event.buttons === 0) return end(event);
      const moved = gesturePointerMove(current(pointer.device), pointer, currentView(canvas));
      follow(canvas, moved.gestures, pointer);
      if (moved.viewport) {
        userTransformedRef.current = true;
        queueGestureViewport(moved.viewport);
      }
    };
    // While another tab or window has focus, the page sees no pointer, and a
    // release there never reaches it. Every gesture ends, and the canvas lets
    // go of the pointers it holds, so the next press goes where it lands.
    const blur = () => {
      const canvas = viewportRef.current;
      if (!canvas) return;
      // The pointers the canvas may hold: every gesture's, and those of a move
      // another device took over, which keep their capture until released.
      const held = new Set(swallowPointersRef.current);
      for (const gesture of Object.values(gesturesRef.current)) {
        if (gesture.kind === "press") held.add(gesture.pointer.id);
        if (gesture.kind === "still" || gesture.kind === "move") for (const { id } of gesture.pointers) held.add(id);
      }
      for (const id of held) if (canvas.hasPointerCapture(id)) canvas.releasePointerCapture(id);
      pressTargetsRef.current.clear();
      follow(canvas, NO_GESTURES);
      commitGestureViewport();
    };
    // Capture phase: nothing on the page can stop these from arriving.
    window.addEventListener("pointerdown", down, true);
    window.addEventListener("pointermove", move, true);
    window.addEventListener("pointerup", end, true);
    window.addEventListener("pointercancel", end, true);
    window.addEventListener("blur", blur);
    return () => {
      window.removeEventListener("pointerdown", down, true);
      window.removeEventListener("pointermove", move, true);
      window.removeEventListener("pointerup", end, true);
      window.removeEventListener("pointercancel", end, true);
      window.removeEventListener("blur", blur);
    };
  }, [follow, queueGestureViewport, commitGestureViewport, stopAnimating]);

  const handleClickCapture = useCallback((event: React.MouseEvent<HTMLDivElement>) => {
    // A click names the pointer that made it; a keyboard click names none.
    const { pointerId } = event.nativeEvent as Partial<PointerEvent>;
    if (pointerId === undefined || !swallowPointersRef.current.delete(pointerId)) return;
    event.stopPropagation();
    event.preventDefault();
  }, []);

  const toggleRelationKind = useCallback((kind: RelationKind) => {
    setActiveRelations((prev) => {
      const next = new Set(prev);
      if (next.has(kind)) next.delete(kind);
      else next.add(kind);
      return next;
    });
  }, []);

  const hasNonRedundantContains = useMemo(() => {
    if (relationIndex.countsByKind.contains === 0) return false;
    for (const [sourceId, rels] of Object.entries(relationIndex.outgoing)) {
      for (const rel of rels) {
        if (rel.kind === "contains" && !isHierarchyRedundantRelation(tree, sourceId, rel)) {
          return true;
        }
      }
    }
    return false;
  }, [relationIndex, tree]);

  const presentRelationKinds = useMemo(
    () =>
      RELATION_KINDS.filter(
        (kind) =>
          relationIndex.countsByKind[kind] > 0 &&
          (kind !== "contains" || hasNonRedundantContains),
      ),
    [relationIndex, hasNonRedundantContains],
  );
  const focusSummary = useMemo(() => {
    if (!activeFocusId) return null;
    const focused = tree.nodes[activeFocusId];
    if (!focused?.feature) return null;
    const links = summarizeFeatureLinks(focused.feature.id, tree, relationIndex);
    if (links.total === 0) return null;
    const title = mindMapNodeTitle(focused, locale, missionText(mission, locale));
    return { title, ...links };
  }, [activeFocusId, tree, relationIndex, locale, mission]);
  const activeLinkKinds = presentRelationKinds.filter((kind) => activeRelations.has(kind)).length;
  const [linksOpen, setLinksOpen] = useState(false);
  const [legendOpen, setLegendOpen] = useState(false);
  const linksRef = useRef<HTMLDivElement | null>(null);
  // The link filter closes on Escape or a click outside it.
  useEffect(() => {
    if (!linksOpen) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target as HTMLElement;
      if (linksRef.current?.contains(target)) return;
      if (target.closest?.("[data-mindmap-links-toggle='true']")) return;
      setLinksOpen(false);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      setLinksOpen(false);
    };
    window.addEventListener("pointerdown", onDown);
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("pointerdown", onDown);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [linksOpen]);
  const narrowed = searchQuery.trim() !== "" || layout.totalVisibleFeatures < mission.features.length;

  const matchCount = layout.matchedIds.size;
  const hudButton =
    "inline-flex h-7 items-center gap-1 rounded-control px-2 text-caption text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11";
  const glassPill =
    "border border-surface-border bg-surface/92 shadow-card backdrop-blur-sm";

  return (
    <div
      data-mindmap-root="true"
      data-mindmap-fullscreen={fullscreen ? "true" : "false"}
      className="relative flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas"
    >
      {/* Interactive full-bleed pan/zoom canvas with translucent floating HUDs
          and an optional floating inspector overlay beside it. */}
      <div className={cx("relative flex min-w-0 flex-1", fullscreen ? "min-h-0" : "min-h-[16rem]")}>
      <div
        ref={viewportRef}
        data-mindmap-canvas="true"
        onClickCapture={handleClickCapture}
        className={cx(
          "relative min-w-0 flex-1 touch-none overflow-hidden select-none bg-page-canvas",
          dragging ? "cursor-grabbing" : "cursor-grab",
        )}
      >
        {/* The dot grid and the map each get their own compositor layer while
            a gesture runs: the GPU moves what is drawn instead of repainting
            it every frame. Dropped after, so text is drawn sharp again at the
            new zoom. The grid overhangs by one cell to shift within it. */}
        <div
          ref={gridRef}
          aria-hidden="true"
          className={cx("pointer-events-none absolute -inset-[20px]", dragging && "will-change-transform")}
          style={{
            backgroundImage: "radial-gradient(circle, var(--line) 1px, transparent 1px)",
            backgroundSize: "20px 20px",
            transform: `translate(${transformRef.current.x % 20}px, ${transformRef.current.y % 20}px)`,
          }}
        />
        <div
          ref={sceneRef}
          className={cx(
            "absolute top-0 left-0 origin-top-left",
            dragging && "will-change-transform",
            animating && !dragging && "transition-transform duration-200 ease-out motion-reduce:transition-none",
          )}
          style={{
            width: layout.width,
            height: layout.height,
            transform: `translate(${transformRef.current.x}px, ${transformRef.current.y}px) scale(${transformRef.current.scale})`,
          }}
        >
          <MindMapScene
            layout={layout}
            tree={tree}
            relationEdges={visibleRelationEdges}
            selectedNodeId={selectedNodeId}
            activeFocusId={activeFocusId}
            connectedNodeIds={connectedNodeIds}
            relationIndex={relationIndex}
            locale={locale}
            missionHeading={missionText(mission, locale)}
            truthHighlight={truthHighlight}
            abByFeature={abByFeature}
            onSelectNode={onSelectNode}
            onToggleExpand={toggleExpand}
            onHoverNode={setHoveredNodeId}
          />
        </div>

        {/* Top floating HUD: search, active root-intent filter chip, and canvas controls */}
        <div
          data-mindmap-top-hud="true"
          className={cx(
            "pointer-events-none absolute inset-x-3 top-3 z-10 flex flex-wrap items-start gap-2",
            selectedNodeId && "md:right-[412px]",
          )}
        >
          <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
            <div
              data-mindmap-hud="true"
              className={cx(
                "pointer-events-auto relative flex h-8 min-w-0 flex-1 basis-36 max-w-[15rem] items-center rounded-card sm:max-w-xs",
                glassPill,
              )}
            >
              <Search
                size={13}
                className="pointer-events-none absolute left-2.5 text-faint-foreground"
              />
              <input
                type="text"
                value={searchQuery}
                onChange={(event) => setSearchQuery(event.target.value)}
                placeholder={tr(
                  locale,
                  "搜索能力、文件…",
                  "Filter features, files…",
                )}
                aria-label={tr(locale, "筛选思维导图", "Filter mind map")}
                className={cx(
                  "h-full w-full rounded-card bg-transparent pl-7 pr-7 text-caption text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING,
                )}
              />
              {searchQuery && (
                <button
                  type="button"
                  onClick={() => setSearchQuery("")}
                  aria-label={tr(locale, "清除搜索", "Clear search")}
                  className="absolute right-1.5 grid size-5 place-items-center rounded text-faint-foreground hover:text-foreground"
                >
                  <X size={12} />
                </button>
              )}
            </div>

            {searchQuery.trim() !== "" && (
              <span
                data-mindmap-hud="true"
                className="pointer-events-auto tnum inline-flex h-7 items-center rounded-chip bg-info-tint px-2 text-micro font-medium text-info shadow-card"
              >
                {tr(
                  locale,
                  `${matchCount} 个匹配`,
                  `${matchCount} match${matchCount === 1 ? "" : "es"}`,
                )}
              </span>
            )}

            {intentClause && onClearIntentFilter && (
              <div
                data-mindmap-hud="true"
                data-mindmap-intent-chip="true"
                className="pointer-events-auto inline-flex h-8 max-w-full items-center gap-1.5 rounded-card border border-info/30 bg-info-tint/95 px-2.5 text-caption text-info shadow-card backdrop-blur-sm sm:max-w-[22rem]"
              >
                <Crosshair size={12} className="shrink-0" aria-hidden="true" />
                <span className="min-w-0 truncate font-medium" title={intentClause.statement}>
                  {intentClause.statement}
                </span>
                {intentMatchedIds && (
                  <span className="tnum shrink-0 text-micro opacity-80">
                    {intentMatchedIds.size}
                  </span>
                )}
                <button
                  type="button"
                  onClick={onClearIntentFilter}
                  aria-label={tr(locale, "清除根意图筛选", "Clear root intent filter")}
                  title={tr(locale, "清除根意图筛选", "Clear root intent filter")}
                  className={cx(
                    "grid size-5 shrink-0 place-items-center rounded-chip hover:bg-info/15",
                    FOCUS_RING,
                  )}
                >
                  <X size={12} aria-hidden="true" />
                </button>
              </div>
            )}

            {focusSummary && (
              <div
                data-mindmap-focus-summary="true"
                className={cx(
                  "tnum max-w-full truncate rounded-chip px-2.5 py-1 text-micro text-foreground",
                  glassPill,
                )}
              >
                <span className="font-medium">{focusSummary.title}</span>
                <span className="text-muted-foreground">
                  {tr(
                    locale,
                    ` · 依赖 ${focusSummary.outgoing} · 被依赖 ${focusSummary.incoming}`,
                    ` · ${focusSummary.outgoing} out · ${focusSummary.incoming} in`,
                  )}
                </span>
              </div>
            )}

            {narrowed && !focusSummary && (
              <span
                className={cx(
                  "tnum rounded-chip px-2 py-0.5 text-micro text-muted-foreground",
                  glassPill,
                )}
              >
                {tr(
                  locale,
                  `显示 ${layout.totalVisibleFeatures}/${mission.features.length}`,
                  `${layout.totalVisibleFeatures}/${mission.features.length} shown`,
                )}
              </span>
            )}
          </div>

          <div
            data-mindmap-hud="true"
            data-mindmap-toolrow="true"
            className={cx(
              "pointer-events-auto ml-auto flex shrink-0 items-center gap-0.5 rounded-card p-0.5",
              glassPill,
            )}
          >
            {fullscreenDetailsButton}
            {!tree.hasExplicitHierarchy && mission.features.length > 12 && (
              <div
                className="flex shrink-0 items-center gap-0.5 pr-1"
                role="group"
                aria-label={tr(locale, "分支分组方式", "Branch grouping")}
              >
                {(
                  [
                    ["auto", tr(locale, "按主题", "Topic")],
                    ["state", tr(locale, "按状态", "State")],
                  ] as const
                ).map(([mode, label]) => (
                  <button
                    key={mode}
                    type="button"
                    onClick={() => onGroupingModeChange(mode)}
                    aria-pressed={groupingMode === mode}
                    className={cx(chip(groupingMode === mode), "h-7 px-2", FOCUS_RING)}
                  >
                    {label}
                  </button>
                ))}
              </div>
            )}

            <button
              type="button"
              onClick={handleToggleExpandAll}
              title={fullyExpanded ? tr(locale, "收起分支", "Collapse") : tr(locale, "全部展开", "Expand all")}
              aria-pressed={fullyExpanded}
              className={cx(hudButton, "shrink-0", FOCUS_RING)}
            >
              {fullyExpanded ? <ChevronsDownUp size={13} aria-hidden="true" /> : <ChevronsUpDown size={13} aria-hidden="true" />}
              <span className="max-md:sr-only">{fullyExpanded ? tr(locale, "收起分支", "Collapse") : tr(locale, "全部展开", "Expand all")}</span>
            </button>

            {presentRelationKinds.length > 0 && (
              <button
                type="button"
                onClick={() => setLinksOpen((open) => !open)}
                aria-expanded={linksOpen}
                aria-haspopup="true"
                data-mindmap-links-toggle="true"
                title={tr(locale, `连线筛选 (${activeLinkKinds})`, `Links (${activeLinkKinds})`)}
                className={cx(
                  hudButton,
                  "shrink-0",
                  activeLinkKinds < presentRelationKinds.length && "text-info",
                  FOCUS_RING,
                )}
              >
                <Link2 size={13} aria-hidden="true" />
                <span className="tnum max-sm:sr-only">{tr(locale, `连线 (${activeLinkKinds})`, `Links (${activeLinkKinds})`)}</span>
                <ChevronDown size={11} aria-hidden="true" className={cx("transition-transform", linksOpen && "rotate-180")} />
              </button>
            )}

            {presentRelationKinds.length > 0 && (
              <button
                type="button"
                onClick={() => setShowAllRelations((on) => !on)}
                aria-pressed={showAllRelations}
                data-mindmap-all-links="true"
                title={
                  showAllRelations
                    ? tr(locale, "只显示所选或悬停能力的依赖", "Show only the selected or hovered capability's links")
                    : tr(locale, "显示全部跨分支依赖", "Show every cross-branch link")
                }
                className={cx(hudButton, "shrink-0", showAllRelations && "bg-info-tint text-info hover:text-info", FOCUS_RING)}
              >
                <Network size={13} aria-hidden="true" />
                <span className="max-md:sr-only">{showAllRelations ? tr(locale, "仅看所选", "Selected") : tr(locale, "全部依赖", "All links")}</span>
              </button>
            )}
          </div>
        </div>

      </div>
      {linksOpen && presentRelationKinds.length > 0 && (
        <div
          ref={linksRef}
          role="group"
          aria-label={tr(locale, "连线筛选", "Link filter")}
          data-mindmap-links-menu="true"
          className={cx(
            "absolute top-12 right-3 z-40 flex w-60 max-w-[calc(100%-1.5rem)] flex-col gap-0.5 rounded-card border border-surface-border bg-surface p-1.5 shadow-raised",
            selectedNodeId && "md:right-[412px]",
          )}
        >
          {presentRelationKinds.map((kind) => {
            const meta = RELATION_META[kind];
            const on = activeRelations.has(kind);
            return (
              <button
                key={kind}
                type="button"
                onClick={() => toggleRelationKind(kind)}
                aria-pressed={on}
                className={cx(
                  "flex h-7 items-center gap-2 rounded-control px-2 text-left text-caption transition-colors hover:bg-surface-hover",
                  on ? "text-foreground" : "text-faint-foreground",
                  FOCUS_RING,
                )}
              >
                <svg width="16" height="8" aria-hidden="true" className="shrink-0">
                  <line
                    x1="1"
                    y1="4"
                    x2="15"
                    y2="4"
                    stroke={meta.strokeVar}
                    strokeWidth="2"
                    strokeDasharray={meta.dashArray}
                    opacity={on ? 1 : 0.35}
                  />
                </svg>
                <span className="min-w-0 flex-1 truncate">{relationLabel(kind, locale)}</span>
                <span className="tnum text-micro text-faint-foreground">{relationIndex.countsByKind[kind]}</span>
              </button>
            );
          })}
          {layout.hiddenRelationCount > 0 && (
            <p className="border-t border-surface-border px-2 pt-1.5 pb-0.5 text-micro text-faint-foreground">
              {tr(
                locale,
                `${layout.hiddenRelationCount} 条位于已收起的分支`,
                `${layout.hiddenRelationCount} in collapsed branches`,
              )}
            </p>
          )}
        </div>
      )}
      {canvasOverlay}
      </div>
      {/* Bottom HUD: non-overlapping footer bar below the canvas on mobile;
          floating glass dock pinned bottom-right on desktop. */}
      <div
        data-mindmap-bottom-hud="true"
        className={cx(
          "flex items-center justify-end gap-2",
          "max-md:relative max-md:z-10 max-md:shrink-0 max-md:border-t max-md:border-surface-border max-md:bg-surface/95 max-md:px-3 max-md:py-1.5",
          "md:pointer-events-none md:absolute md:inset-x-3 md:bottom-3 md:z-10 md:items-end",
          selectedNodeId && "max-md:invisible md:right-[412px]",
        )}
      >
        {mission.features.length > 0 && (
          <button
            type="button"
            data-mindmap-hud="true"
            aria-expanded={legendOpen}
            onClick={() => setLegendOpen((v) => !v)}
            className={cx(hudButton, glassPill, "pointer-events-auto rounded-card px-2.5 md:hidden", FOCUS_RING)}
          >
            {tr(locale, "图例", "Legend")}
          </button>
        )}
        <div
          data-mindmap-hud="true"
          className={cx(
            "pointer-events-auto ml-auto flex shrink-0 items-center gap-0.5 rounded-card p-0.5",
            glassPill,
          )}
        >
          <button
            type="button"
            onClick={() => zoomBy(1 / 1.2)}
            title={tr(locale, "缩小", "Zoom out")}
            aria-label={tr(locale, "缩小", "Zoom out")}
            className={cx(
              "grid size-7 place-items-center rounded-control text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:size-11",
              FOCUS_RING,
            )}
          >
            <Minus size={13} />
          </button>
          <span
            className="tnum w-9 text-center text-micro text-muted-foreground"
            title={tr(locale, "当前缩放比例", "Current zoom")}
          >
            {Math.round(transform.scale * 100)}%
          </span>
          <button
            type="button"
            onClick={() => zoomBy(1.2)}
            title={tr(locale, "放大", "Zoom in")}
            aria-label={tr(locale, "放大", "Zoom in")}
            className={cx(
              "grid size-7 place-items-center rounded-control text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:size-11",
              FOCUS_RING,
            )}
          >
            <Plus size={13} />
          </button>
          <span aria-hidden="true" className="mx-0.5 h-4 w-px bg-surface-border" />
          <button
            type="button"
            onClick={handleFitClick}
            title={tr(locale, "缩放到完整显示导图", "Fit map to viewport")}
            aria-label={tr(locale, "自适应", "Fit")}
            className={cx(hudButton, FOCUS_RING)}
          >
            <ScanSearch size={13} />
            <span className="max-sm:sr-only">{tr(locale, "自适应", "Fit")}</span>
          </button>
          <button
            type="button"
            onClick={onToggleFullscreen}
            aria-pressed={fullscreen}
            data-mindmap-fullscreen-toggle="true"
            title={
              fullscreen
                ? tr(locale, "退出全屏（Esc）", "Exit fullscreen (Esc)")
                : tr(locale, "全屏查看导图", "View the map fullscreen")
            }
            aria-label={fullscreen ? tr(locale, "退出全屏", "Exit fullscreen") : tr(locale, "全屏", "Fullscreen")}
            className={cx(
              hudButton,
              fullscreen && "bg-info-tint text-info hover:text-info",
              FOCUS_RING,
            )}
          >
            {fullscreen ? <Minimize2 size={13} /> : <Maximize2 size={13} />}
            <span className="max-sm:sr-only">{fullscreen ? tr(locale, "退出全屏", "Exit fullscreen") : tr(locale, "全屏", "Fullscreen")}</span>
          </button>
        </div>
      </div>
      {/* Truth legend: in-flow clean bar below the canvas on touch/narrow
          screens (never covering bottom cards or the zoom dock); on desktop
          it keeps the floating glass HUD pinned bottom-left. */}
      {mission.features.length > 0 && (
        <div
          data-mindmap-hud="true"
          data-mindmap-truth-legend="true"
          role="group"
          aria-label={tr(locale, "状态图例筛选", "Truth status highlight")}
          className={cx(
            "pointer-events-auto flex flex-wrap items-center gap-1 rounded-card shadow-card backdrop-blur-sm",
            "max-md:absolute max-md:inset-x-3 max-md:bottom-16 max-md:z-20 max-md:p-2",
            !legendOpen && "max-md:hidden",
            "md:absolute md:bottom-3 md:left-3 md:z-10 md:w-fit md:px-2 md:py-1",
            glassPill,
            selectedNodeId ? "md:max-w-[calc(100%-412px-14rem)]" : "md:max-w-[calc(100%-14rem)]",
          )}
        >
          {FEATURE_TRUTH_KINDS.map((kind) => {
            const count = mission.graph.single_truth_counts[kind];
            if (count === 0) return null;
            const active = truthHighlight === kind;
            return (
              <button
                key={kind}
                type="button"
                aria-pressed={active}
                onClick={() => setTruthHighlight((prev) => (prev === kind ? null : kind))}
                title={tr(locale, `仅高亮「${featureTruthLabel(kind, locale)}」节点`, `Highlight ${featureTruthLabel(kind, locale)} nodes`)}
                className={cx(
                  "tnum inline-flex min-h-8 shrink-0 items-center gap-1 whitespace-nowrap rounded-chip px-1.5 py-px text-micro transition-colors pointer-coarse:min-h-11",
                  active
                    ? "bg-surface-selected font-semibold text-foreground ring-1 ring-info"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <span className={cx("size-2 rounded-full", TRUTH_INFO[kind].dot)} />
                <span>{featureTruthLabel(kind, locale)}</span>
                <span className="text-faint-foreground">{count}</span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}

function floatingBottomHudHeight(el: HTMLElement): number {
  const hud = el.closest("[data-mindmap-root]")?.querySelector("[data-mindmap-bottom-hud]");
  return hud && getComputedStyle(hud).position === "absolute" ? hud.clientHeight : 0;
}

/** The map's content: hierarchy curves, typed relation arcs, and cards.
 * Memoized: a pan or zoom changes only the transform around it, so it
 * renders none of this again. */
const MindMapScene = memo(function MindMapScene({
  layout,
  tree,
  relationEdges,
  selectedNodeId,
  activeFocusId,
  connectedNodeIds,
  relationIndex,
  locale,
  missionHeading,
  truthHighlight,
  abByFeature,
  onSelectNode,
  onToggleExpand,
  onHoverNode,
}: {
  layout: MindMapLayout;
  tree: FeatureMindMapTree;
  relationEdges: readonly MindMapRelationEdge[];
  selectedNodeId: string | null;
  activeFocusId: string | null;
  connectedNodeIds: ReadonlySet<string>;
  relationIndex: RelationIndex;
  locale: FeatureLocale;
  missionHeading: string;
  truthHighlight: FeatureTruthKind | null;
  abByFeature?: ReadonlyMap<string, FeatureAbRollup>;
  onSelectNode: (nodeId: string) => void;
  onToggleExpand: (nodeId: string) => void;
  onHoverNode: (nodeId: string | null) => void;
}) {
  const visibleLabelIds = useMemo(
    () => selectVisibleRelationLabels(relationEdges, activeFocusId),
    [relationEdges, activeFocusId],
  );
  return (
    <>
      {/* SVG Layer: Hierarchy curves + Typed relation arcs */}
      <svg
        width={layout.width}
        height={layout.height}
        className="pointer-events-none absolute inset-0 overflow-visible"
        aria-hidden="true"
      >
        <defs>
          {RELATION_KINDS.map((kind) => (
            <marker
              key={kind}
              id={`arrow-${kind}`}
              viewBox="0 0 10 10"
              refX="8.5"
              refY="5"
              markerWidth="6"
              markerHeight="6"
              orient="auto-start-reverse"
            >
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill={RELATION_META[kind].strokeVar} />
            </marker>
          ))}
        </defs>

        {/* Orthogonal trunk hierarchy edges */}
        <g>
          {layout.hierarchyEdges.map((edge) => {
            const highlighted =
              activeFocusId !== null &&
              (edge.sourceId === activeFocusId || edge.targetId === activeFocusId);
            return (
              <path
                key={edge.id}
                d={edge.path}
                fill="none"
                stroke="var(--accent-ink)"
                strokeWidth={highlighted ? 2 : 1.25}
                strokeLinecap="round"
                opacity={highlighted ? 1 : activeFocusId ? 0.2 : 0.5}
              />
            );
          })}
        </g>

        {/* Cross-cutting typed relation edges */}
        <g>
          {relationEdges.map((edge) => (
            <RelationArc
              key={edge.id}
              edge={edge}
              activeFocusId={activeFocusId}
            />
          ))}
        </g>
      </svg>

      {/* HTML Node Layer */}
      {layout.nodes.map((positioned) => (
        <MindMapNodeCard
          key={positioned.id}
          positioned={positioned}
          tree={tree}
          selected={selectedNodeId === positioned.id}
          connected={activeFocusId !== null && connectedNodeIds.has(positioned.id)}
          hasFocus={activeFocusId !== null}
          truthHighlight={truthHighlight}
          relationIndex={relationIndex}
          locale={locale}
          missionHeading={missionHeading}
          abRollup={positioned.node.feature ? abByFeature?.get(positioned.node.feature.id) : undefined}
          onSelect={() => onSelectNode(positioned.id)}
          onToggleExpand={() => onToggleExpand(positioned.id)}
          onHoverChange={(hovering) => onHoverNode(hovering ? positioned.id : null)}
        />
      ))}

      {/* Focused Relation Pill Layer (HTML above cards so cross-column pills never clip) */}
      {relationEdges.map((edge) => {
        if (!visibleLabelIds.has(edge.id)) return null;
        return (
          <RelationPill
            key={`pill:${edge.id}`}
            edge={edge}
            activeFocusId={activeFocusId}
            locale={locale}
          />
        );
      })}
    </>
  );
});

function RelationArc({
  edge,
  activeFocusId,
}: {
  edge: MindMapRelationEdge;
  activeFocusId: string | null;
}) {
  const meta = RELATION_META[edge.kind];
  const isOutgoing = activeFocusId !== null && edge.sourceId === activeFocusId;
  const isIncoming = activeFocusId !== null && edge.targetId === activeFocusId;
  const connected = isOutgoing || isIncoming;
  const dimmed = activeFocusId !== null && !connected;
  const dashArray = isIncoming && !isOutgoing ? (meta.dashArray ?? "4 3") : meta.dashArray;

  return (
    <g opacity={dimmed ? 0.08 : connected ? (isOutgoing ? 0.96 : 0.78) : 0.2}>
      <path
        d={edge.path}
        fill="none"
        stroke={meta.strokeVar}
        strokeWidth={connected ? (isOutgoing ? 2.1 : 1.65) : 1.15}
        strokeDasharray={dashArray}
        markerEnd={`url(#arrow-${edge.kind})`}
      />
    </g>
  );
}

function RelationPill({
  edge,
  activeFocusId,
  locale,
}: {
  edge: MindMapRelationEdge;
  activeFocusId: string | null;
  locale: FeatureLocale;
}) {
  const isOutgoing = activeFocusId !== null && edge.sourceId === activeFocusId;
  const isIncoming = activeFocusId !== null && edge.targetId === activeFocusId;
  if (!isOutgoing && !isIncoming) return null;

  const meta = RELATION_META[edge.kind];
  const kindLabel = relationLabel(edge.kind, locale, isIncoming && !isOutgoing);
  const labelText =
    edge.bundleCount && edge.bundleCount > 1
      ? `${kindLabel} ×${edge.bundleCount}`
      : edge.label
        ? `${kindLabel}: ${edge.label}`
        : kindLabel;
  const shownLabel = labelText.length > 30 ? `${labelText.slice(0, 29)}…` : labelText;

  return (
    <div
      data-mindmap-relation-pill={edge.id}
      aria-hidden="true"
      className="pointer-events-none absolute -translate-x-1/2 -translate-y-1/2 whitespace-nowrap rounded-md border bg-[var(--surface)] px-2 py-[2px] text-[10.5px] leading-[14px] text-[var(--foreground)] shadow-sm"
      style={{
        left: `${edge.labelX}px`,
        top: `${edge.labelY}px`,
        borderColor: meta.strokeVar,
        zIndex: 25,
      }}
    >
      {shownLabel}
    </div>
  );
}

function TruthMiniBar({
  counts,
  total,
  className,
}: {
  counts: SingleTruthCounts;
  total: number;
  className?: string;
}) {
  if (total <= 0) return null;
  const pct = (n: number) => `${Math.round((n / total) * 1000) / 10}%`;
  return (
    <span
      aria-hidden="true"
      className={cx("flex h-1.5 w-12 shrink-0 overflow-hidden rounded-full bg-inset", className)}
    >
      {counts.live > 0 && <span style={{ width: pct(counts.live) }} className="bg-ok-mark" />}
      {counts.verified > 0 && <span style={{ width: pct(counts.verified) }} className="bg-info" />}
      {counts.unproven > 0 && <span style={{ width: pct(counts.unproven) }} className="bg-wait-mark" />}
      {counts.unverified_live_drift > 0 && (
        <span style={{ width: pct(counts.unverified_live_drift) }} className="bg-fail-mark" />
      )}
      {counts.undefined > 0 && <span style={{ width: pct(counts.undefined) }} className="bg-line-strong" />}
    </span>
  );
}

function MindMapNodeCard({
  positioned,
  tree,
  selected,
  connected,
  hasFocus,
  truthHighlight,
  relationIndex,
  locale,
  missionHeading,
  abRollup,
  onSelect,
  onToggleExpand,
  onHoverChange,
}: {
  positioned: PositionedMindMapNode;
  tree: FeatureMindMapTree;
  selected: boolean;
  connected: boolean;
  hasFocus: boolean;
  truthHighlight: FeatureTruthKind | null;
  relationIndex: RelationIndex;
  locale: FeatureLocale;
  missionHeading: string;
  abRollup?: FeatureAbRollup;
  onSelect: () => void;
  onToggleExpand: () => void;
  onHoverChange: (hovering: boolean) => void;
}) {
  const { node } = positioned;
  const feature = node.feature;
  const isRoot = node.nodeKind === "mission";

  const linkSummary = feature
    ? summarizeFeatureLinks(feature.id, tree, relationIndex)
    : { outgoing: 0, incoming: 0, total: 0 };
  const summaryText = feature ? featureSummary(feature, locale) : null;
  const fallbackSubtitle =
    feature && !summaryText
      ? positioned.hasChildren
        ? tr(
            locale,
            `包含 ${node.descendantCount} 项子能力`,
            `Owns ${node.descendantCount} sub-capabilities`,
          )
        : feature.objectives.length > 0
          ? tr(
              locale,
              `关联目标 ${feature.objectives.slice(0, 3).map((obj) => objectiveName(0, obj).replace(/^0\//, "#")).join(", ")}`,
              `Goals ${feature.objectives.slice(0, 3).join(", ")}`,
            )
          : null
      : null;

  const matchesTruthHighlight =
    truthHighlight === null ||
    (feature ? feature.single_truth.kind === truthHighlight : node.truthCounts[truthHighlight] > 0);
  const dimmed =
    positioned.isDimmed ||
    (hasFocus && !connected && !selected) ||
    (!matchesTruthHighlight && !selected);
  const displayTitle = mindMapNodeTitle(node, locale, missionHeading);
  const hoverTitle =
    feature && displayTitle !== feature.title
      ? `${displayTitle}\n${feature.title}`
      : feature
        ? feature.title
        : displayTitle === node.title
          ? node.title
          : `${displayTitle}\n${node.title}`;

  return (
    <div
      data-mindmap-node="true"
      onMouseEnter={() => onHoverChange(true)}
      onMouseLeave={() => onHoverChange(false)}
      style={{
        left: 0,
        top: 0,
        transform: `translate3d(${positioned.x}px, ${positioned.y}px, 0)`,
        width: positioned.width,
        height: positioned.height,
      }}
      className={cx(
        "absolute flex items-stretch rounded-card border shadow-card transition-[box-shadow,opacity,border-color]",
        isRoot ? "bg-primary text-primary-foreground" : feature ? "bg-surface" : "bg-inset",
        selected
          ? "border-accent-ink ring-2 ring-accent-ink/30 shadow-raised z-20"
          : positioned.isMatch
            ? "border-info ring-2 ring-info/30 z-10"
            : connected
              ? "border-line-strong shadow-raised z-10"
              : "border-surface-border hover:border-line-strong",
        dimmed && "opacity-45",
      )}
    >
      {/* Clickable node body */}
      <button
        type="button"
        onClick={onSelect}
        className={cx(
          "flex min-w-0 flex-1 flex-col justify-between pr-2.5 pl-3 text-left rounded-l-card",
          positioned.height < 80 ? "py-1.5" : "py-2",
          !positioned.hasChildren && "rounded-r-card",
          FOCUS_RING,
        )}
      >
        {isRoot ? (
          <>
            <span className="line-clamp-2 text-body font-semibold leading-snug" title={hoverTitle}>
              {displayTitle}
            </span>
            <div className="flex flex-col gap-1">
              <span className="tnum flex items-center gap-1.5 text-caption">
                <Network size={13} aria-hidden="true" />
                {node.truthCounts.live > 0
                  ? tr(locale, `已上线 ${node.truthCounts.live}/${node.totalFeatures}`, `${node.truthCounts.live}/${node.totalFeatures} live`)
                  : node.truthCounts.verified > 0
                    ? tr(locale, `已验证 ${node.truthCounts.verified}/${node.totalFeatures}`, `${node.truthCounts.verified}/${node.totalFeatures} verified`)
                    : tr(locale, `${node.totalFeatures} 项能力`, `${node.totalFeatures} capabilities`)}
                {node.totalFiles > 0 && (
                  <span className="ml-auto inline-flex items-center gap-1 opacity-85">
                    <FileCode size={12} aria-hidden="true" /> {node.totalFiles}
                  </span>
                )}
              </span>
              <TruthMiniBar
                counts={node.truthCounts}
                total={node.totalFeatures}
                className="h-1 w-full bg-primary-foreground/20"
              />
            </div>
          </>
        ) : feature ? (
          <>
            <div className="flex min-w-0 items-center gap-1.5">
              <span
                data-single-truth={feature.single_truth.kind}
                title={featureTruthDetail(feature.single_truth, locale)}
                className={cx(
                  "inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
                  TRUTH_INFO[feature.single_truth.kind].badge,
                )}
              >
                <span className={cx("size-1.5 rounded-full", TRUTH_INFO[feature.single_truth.kind].dot)} />
                {featureTruthLabel(feature.single_truth.kind, locale)}
              </span>
              {feature.priority && (feature.priority.band !== "P2" || feature.priority.chain === "main") && (
                <span
                  data-priority-band={feature.priority.band}
                  data-chain-tier={feature.priority.chain}
                  title={tr(
                    locale,
                    `重要性 ${feature.priority.priority_score} 分 (${CHAIN_TIER_LABEL[feature.priority.chain].zh} · 致命${feature.priority.fatality_score} / 热度${feature.priority.heat_score} / 影响${feature.priority.blast_score})`,
                    `Priority ${feature.priority.priority_score} (${CHAIN_TIER_LABEL[feature.priority.chain].en} · Fatality ${feature.priority.fatality_score} / Heat ${feature.priority.heat_score} / Blast ${feature.priority.blast_score})`,
                  )}
                  className={cx(
                    "tnum inline-flex shrink-0 items-center gap-0.5 rounded-chip px-1 py-px font-mono text-micro font-semibold ring-1 ring-inset",
                    PRIORITY_BAND_STYLE[feature.priority.band],
                  )}
                >
                  {feature.priority.band}
                  {feature.priority.chain === "main" && (
                    <span className="font-sans font-medium opacity-85">·{CHAIN_TIER_LABEL.main[locale]}</span>
                  )}
                </span>
              )}
              {feature.kind !== "capability" && (
                <span className="truncate text-micro text-faint-foreground" title={feature.kind}>
                  {featureKindLabel(feature.kind, locale)}
                </span>
              )}
              <span className="ml-auto flex shrink-0 items-center gap-1">
                {abRollup && abRollup.total > 0 && (
                  <span
                    title={tr(
                      locale,
                      `隐式关联 ${abRollup.total} 次 A/B 实验（通过 ${abRollup.accepted} · 累积 ${formatSpeedup(abRollup.chainedE2e)}）`,
                      `${abRollup.total} linked A/B runs (${abRollup.accepted} accepted · chained ${formatSpeedup(abRollup.chainedE2e)})`,
                    )}
                    className={cx(
                      "tnum inline-flex items-center gap-0.5 rounded-chip px-1 font-mono text-micro",
                      abRollup.chainedE2e !== null && abRollup.chainedE2e > 1.01
                        ? "bg-ok-tint text-success"
                        : "bg-info-tint text-info",
                    )}
                  >
                    <FlaskConical size={9} aria-hidden="true" />
                    {abRollup.chainedE2e !== null && abRollup.chainedE2e > 1.01
                      ? `${abRollup.total}·${formatSpeedup(abRollup.chainedE2e)}`
                      : abRollup.total}
                  </span>
                )}
                {feature.blocked && (
                  <span
                    title={tr(locale, "已阻塞", "Blocked")}
                    className="inline-flex items-center text-destructive"
                  >
                    <OctagonAlert size={11} />
                  </span>
                )}
                {feature.gaps.length > 0 && (
                  <span
                    title={tr(
                      locale,
                      `${feature.gaps.length} 处待补缺口`,
                      `${feature.gaps.length} gap${feature.gaps.length === 1 ? "" : "s"} to close`,
                    )}
                    className="tnum inline-flex items-center gap-0.5 rounded-chip bg-wait-tint px-1 text-micro text-warning"
                  >
                    <CircleDashed size={10} aria-hidden="true" />
                    {feature.gaps.length}
                  </span>
                )}
              </span>
            </div>

            <div className="min-w-0">
              <div
                className={cx(
                  "font-semibold text-foreground",
                  positioned.compact && positioned.height < 80
                    ? "truncate text-label leading-snug"
                    : positioned.compact
                      ? "line-clamp-2 text-label leading-snug"
                      : "truncate text-label",
                )}
                title={hoverTitle}
              >
                {displayTitle}
              </div>
              {!positioned.compact && (summaryText || fallbackSubtitle) && (
                <div
                  className="mt-0.5 line-clamp-2 text-caption leading-[1.35] text-muted-foreground"
                  title={summaryText ?? fallbackSubtitle ?? undefined}
                >
                  {summaryText ?? fallbackSubtitle}
                </div>
              )}
            </div>

            <div className="flex min-w-0 items-center gap-2 text-micro text-faint-foreground">
              {positioned.hasChildren ? (
                <span className="flex min-w-0 flex-1 items-center gap-1.5">
                  <TruthMiniBar
                    counts={node.truthCounts}
                    total={node.totalFeatures}
                    className={positioned.compact ? "h-1 min-w-8 flex-1 max-w-20" : undefined}
                  />
                  <span className="tnum shrink-0 text-muted-foreground">
                    {positioned.compact && (node.truthCounts.live > 0 || node.truthCounts.verified > 0)
                      ? `${node.truthCounts.live + node.truthCounts.verified}/${node.totalFeatures}`
                      : tr(locale, `${node.descendantCount} 项`, `${node.descendantCount}`)}
                  </span>
                  {!positioned.compact && node.totalFiles > 0 && (
                    <span className="tnum inline-flex items-center gap-0.5">
                      <FileCode size={10} aria-hidden="true" />
                      {node.totalFiles}
                    </span>
                  )}
                </span>
              ) : (
                <span className="flex min-w-0 items-center gap-2">
                  {feature.files.length > 0 && (
                    <span
                      className="tnum inline-flex items-center gap-0.5"
                      title={tr(
                        locale,
                        `关联 ${feature.files.length} 个代码文件`,
                        `${feature.files.length} repo file${feature.files.length === 1 ? "" : "s"}`,
                      )}
                    >
                      <FileCode size={10} aria-hidden="true" />
                      {tr(locale, `${feature.files.length} 文件`, `${feature.files.length}f`)}
                    </span>
                  )}
                  {!positioned.compact && feature.objectives.length > 0 && (
                    <span className="tnum">
                      {tr(locale, `目标 ${feature.objectives.length}`, `${feature.objectives.length} goal${feature.objectives.length === 1 ? "" : "s"}`)}
                    </span>
                  )}
                </span>
              )}

              {!positioned.compact && linkSummary.total > 0 && (
                <span
                  className="tnum ml-auto flex shrink-0 items-center gap-1 text-info"
                  title={tr(
                    locale,
                    `依赖 ${linkSummary.outgoing} 项 · 被 ${linkSummary.incoming} 项依赖`,
                    `${linkSummary.outgoing} outgoing · ${linkSummary.incoming} incoming link(s)`,
                  )}
                >
                  <Link2 size={10} aria-hidden="true" />
                  {linkSummary.outgoing > 0 && (
                    <span>{tr(locale, `依${linkSummary.outgoing}`, `→${linkSummary.outgoing}`)}</span>
                  )}
                  {linkSummary.incoming > 0 && (
                    <span className="text-muted-foreground">
                      {tr(locale, `被${linkSummary.incoming}`, `←${linkSummary.incoming}`)}
                    </span>
                  )}
                </span>
              )}
            </div>
          </>
        ) : (
          <>
            <div className="flex items-center gap-1.5">
              {node.clusterState && (
                <span
                  className={cx("size-2 shrink-0 rounded-full", STATE_INFO[node.clusterState].dot)}
                />
              )}
              <span className="truncate text-label font-semibold text-foreground" title={hoverTitle}>
                {displayTitle}
              </span>
            </div>
            <div className="flex flex-col gap-1 text-micro text-muted-foreground">
              <div className="flex items-center gap-2">
                <TruthMiniBar counts={node.truthCounts} total={node.totalFeatures} />
                <span className="tnum font-medium">
                  {tr(locale, `${node.totalFeatures} 项能力`, `${node.totalFeatures} capabilities`)}
                </span>
                {node.totalFiles > 0 && (
                  <span className="tnum ml-auto inline-flex items-center gap-0.5 text-faint-foreground">
                    <FileCode size={10} aria-hidden="true" />
                    {node.totalFiles}
                  </span>
                )}
              </div>
              <div className="flex items-center gap-2">
                {FEATURE_TRUTH_KINDS.map((kind) =>
                  node.truthCounts[kind] > 0 ? (
                    <span
                      key={kind}
                      title={`${node.truthCounts[kind]} ${featureTruthLabel(kind, locale)}`}
                      className="tnum inline-flex items-center gap-1"
                    >
                      <span className={cx("size-1.5 rounded-full", TRUTH_INFO[kind].dot)} />
                      {node.truthCounts[kind]}
                    </span>
                  ) : null,
                )}
              </div>
            </div>
          </>
        )}
      </button>

      {/* Expand / Collapse button on right edge */}
      {positioned.hasChildren && (
        <button
          type="button"
          onClick={(event) => {
            event.stopPropagation();
            onToggleExpand();
          }}
          aria-expanded={positioned.expanded}
          aria-label={
            positioned.expanded
              ? tr(locale, `收起 ${displayTitle}`, `Collapse ${node.title}`)
              : tr(
                  locale,
                  `展开 ${displayTitle}（+${positioned.collapsedCount}）`,
                  `Expand ${node.title} (+${positioned.collapsedCount})`,
                )
          }
          title={
            positioned.expanded
              ? tr(locale, "收起分支", "Collapse branch")
              : tr(
                  locale,
                  `展开分支（+${positioned.collapsedCount} 个节点）`,
                  `Expand branch (+${positioned.collapsedCount} nodes)`,
                )
          }
          className={cx(
            "flex w-9 shrink-0 flex-col items-center justify-center gap-0.5 rounded-r-card border-l transition-colors pointer-coarse:w-[70px]",
            isRoot
              ? "border-primary-foreground/25 hover:bg-primary-foreground/15"
              : "border-surface-border bg-page-canvas/70 text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING,
          )}
        >
          {positioned.expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
          {!positioned.expanded && positioned.collapsedCount > 0 && (
            <span className="tnum rounded-chip bg-surface-selected px-1 text-[10px] font-medium text-foreground">
              +{positioned.collapsedCount}
            </span>
          )}
        </button>
      )}
      {/* After the buttons, so each card keeps its body button first. */}
      {feature && (
        <span
          aria-hidden="true"
          className={cx(
            "pointer-events-none absolute inset-y-2 left-0 w-1 rounded-r-full",
            TRUTH_INFO[feature.single_truth.kind].dot,
          )}
        />
      )}
    </div>
  );
}
