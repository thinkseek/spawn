"use client";

import { createElement, type ReactNode } from "react";

/** An icon from Hugeicons (e.g. `import { Clock01Icon } from "@hugeicons/core-free-icons"`) – drawn inline */
export type HugeIcon = readonly (readonly [string, { readonly [key: string]: string | number }])[];

const isHugeIcon = (icon: unknown): icon is HugeIcon =>
  Array.isArray(icon) &&
  icon.length > 0 &&
  icon.every((part) => Array.isArray(part) && typeof part[0] === "string");

/** Draws a Hugeicons icon object as an inline SVG at `stroke`; anything else is shown as it is */
export function Glyph({
  icon,
  stroke,
}: {
  icon: ReactNode | HugeIcon;
  stroke: number;
}) {
  if (!isHugeIcon(icon)) return <>{icon}</>;
  return (
    <svg viewBox="0 0 24 24" fill="none" focusable="false">
      {icon.map(([tag, { key, ...attrs }], i) =>
        createElement(tag, {
          ...attrs,
          key: String(key ?? i),
          ...("strokeWidth" in attrs ? { strokeWidth: stroke } : null),
        }),
      )}
    </svg>
  );
}
