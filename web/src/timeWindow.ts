export interface Domain {
  from: number;
  to: number;
}

export type Follow =
  | { mode: "fit" }
  | { mode: "tail"; width: number }
  | { mode: "since"; from: number }
  | { mode: "fixed"; domain: Domain };

export function refollow(follow: Follow, map: (time: number) => number): Follow {
  if (follow.mode === "since") return { mode: "since", from: map(follow.from) };
  if (follow.mode === "fixed") {
    return { mode: "fixed", domain: { from: map(follow.domain.from), to: map(follow.domain.to) } };
  }
  return follow;
}

export function todayWindow(
  fold: (time: number) => number,
  span: { start: number; end: number },
  now: number,
  day: number,
): Follow {
  const from = (span.end >= now - day ? now : span.end) - day;
  if (from <= span.start) return { mode: "fit" };
  return { mode: "since", from: fold(from) };
}

export const MIN_WINDOW_MS = 200;

export function fitDomain(span: { start: number; end: number }): Domain {
  const width = Math.max(span.end - span.start, 1_000);
  const pad = width * 0.02;
  return { from: span.start - pad, to: span.start + width + pad };
}

export function clampDomain(domain: Domain, extent: Domain): Domain {
  const extentWidth = extent.to - extent.from;
  let width = Math.min(Math.max(domain.to - domain.from, MIN_WINDOW_MS), extentWidth);
  if (!Number.isFinite(width) || width <= 0) width = extentWidth;
  const from = Math.min(Math.max(domain.from, extent.from), extent.to - width);
  return { from, to: from + width };
}

export function zoomDomain(domain: Domain, factor: number, anchor: number, extent: Domain): Domain {
  const at = Math.min(Math.max(anchor, domain.from), domain.to);
  return clampDomain(
    { from: at - (at - domain.from) * factor, to: at + (domain.to - at) * factor },
    extent,
  );
}

export function panDomain(domain: Domain, delta: number, extent: Domain): Domain {
  return clampDomain({ from: domain.from + delta, to: domain.to + delta }, extent);
}

export function tickPattern(stepMs: number): string {
  if (stepMs < 1_000) return "%H:%M:%S.%L";
  if (stepMs < 60_000) return "%H:%M:%S";
  return "%H:%M";
}
