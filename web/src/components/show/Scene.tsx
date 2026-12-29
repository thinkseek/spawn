import { AnimatePresence, animate, motion, useMotionValue, useTransform } from "motion/react";
import { memo, useEffect, useMemo } from "react";

import { useLocale, verdictLabel } from "../ui";
import type { Stage, StageAgent } from "../../show";
import {
  COLUMNS,
  COLUMN_Y,
  GITHUB_RADIUS,
  HEIGHT,
  PLACE_SPECS,
  SOURCES,
  TONE_COLOR,
  VERDICT_COLOR,
  WIDTH,
  localizeShowAgentLabel,
  pointOf,
  routePath,
  type PlaceSpec,
} from "./layout";
import type { SceneMark } from "./useShowFeed";

const INK = "var(--ink)";
const MUTED = "var(--ink-2)";
const FAINT = "var(--ink-3)";
const GUIDE = "color-mix(in oklch, var(--ink-2) 24%, transparent)";
const GUIDES = [
  ["supervisor", "gateway"],
  ["gateway", "dispatcher"],
  ["dispatcher", "bridge"],
  ["integrator", "gate"],
  ["workspace", "integrator"],
  ["workspace", "sources"],
  ["log", "transcripts"],
] as const;

export function Scene(p: {
  stage: Stage;
  marks: SceneMark[];
  reduced: boolean;
  onMarkDone: (id: number) => void;
}) {
  const { stage, marks, reduced, onMarkDone } = p;
  const { t } = useLocale();
  return (
    <svg
      viewBox={`0 0 ${WIDTH} ${HEIGHT}`}
      preserveAspectRatio="xMidYMid meet"
      className="absolute inset-0 size-full"
      role="img"
      aria-label={t(
        "Spawn 控制面、算力层与存储层的实时事件拓扑图",
        "Spawn's compute, storage and control, with each logged event moving between them",
      )}
    >
      <g aria-hidden="true">
        {COLUMNS.map((col) => (
          <g key={col.label}>
            <rect
              x={col.zone.x}
              y={col.zone.y}
              width={col.zone.width}
              height={col.zone.height}
              rx={16}
              fill="var(--surface)"
              fillOpacity={0.45}
              stroke="var(--line)"
              strokeOpacity={0.45}
              strokeWidth={1}
            />
            <text
              x={col.x}
              y={COLUMN_Y}
              textAnchor="middle"
              fill={FAINT}
              fontSize={12}
              letterSpacing="0.14em"
              style={{ textTransform: "uppercase" }}
            >
              {t(col.labelZh, col.label)}
            </text>
          </g>
        ))}
        <g fill="none" stroke={GUIDE} strokeWidth={1}>
          {GUIDES.map(([from, to]) => {
            const d = routePath([from, to], stage);
            return d ? <path key={`${from}-${to}`} d={d} /> : null;
          })}
        </g>
        <g>
          <circle
            cx={SOURCES.x}
            cy={SOURCES.y}
            r={GITHUB_RADIUS}
            fill="none"
            stroke="color-mix(in oklch, var(--ink-3) 16%, transparent)"
            strokeDasharray="2 6"
          />
          <text x={SOURCES.x} y={SOURCES.y - GITHUB_RADIUS - 10} textAnchor="middle" fill={FAINT} fontSize={12}>
            GitHub
          </text>
        </g>
        {Object.entries(PLACE_SPECS).map(([key, place]) =>
          key === "github" ? null : <PlaceNode key={key} place={place} />,
        )}
        <AnimatePresence>
          {Object.values(stage.agents).map((agent) => (
            <AgentNode key={agent.agentId} agent={agent} stage={stage} reduced={reduced} />
          ))}
        </AnimatePresence>
        {marks.map((mark) => (
          <Mark key={mark.id} mark={mark} reduced={reduced} onDone={onMarkDone} />
        ))}
      </g>
    </svg>
  );
}

function PlaceNode({ place }: { place: PlaceSpec }) {
  const { t } = useLocale();
  const big = place.label === "event log";
  return (
    <g>
      {place.shape === "control" ? (
        <circle cx={place.x} cy={place.y} r={7} fill="none" stroke={MUTED} strokeWidth={1.5} />
      ) : (
        <rect
          x={place.x - (big ? 13 : 7)}
          y={place.y - (big ? 13 : 7)}
          width={big ? 26 : 14}
          height={big ? 26 : 14}
          rx={big ? 5 : 3}
          fill={big ? "var(--selected)" : "var(--hover)"}
          stroke={big ? MUTED : "none"}
          strokeOpacity={0.35}
        />
      )}
      <text
        x={place.x}
        y={place.y + (big ? 34 : 26)}
        textAnchor="middle"
        fill={MUTED}
        fontSize={13}
        paintOrder="stroke"
        stroke="var(--canvas)"
        strokeWidth={5}
        strokeLinejoin="round"
      >
        {t(place.labelZh, place.label)}
      </text>
    </g>
  );
}

function AgentNode({ agent, stage, reduced }: { agent: StageAgent; stage: Stage; reduced: boolean }) {
  const { locale } = useLocale();
  const at = pointOf(agent.key, stage);
  if (!at) return null;
  const radius = agent.role === "worker" ? 8 : 13;
  const breathing = agent.running && !reduced;
  return (
    <motion.g
      initial={{ opacity: 0 }}
      animate={{ opacity: agent.running || agent.role !== "worker" ? 1 : 0.4 }}
      exit={{ opacity: 0 }}
      transition={{ duration: 0.9, ease: "easeOut" }}
    >
      <motion.circle
        cx={at.x}
        cy={at.y}
        fill={INK}
        initial={false}
        animate={
          breathing
            ? { r: [radius + 4, radius + 11, radius + 4], opacity: [0.05, 0.13, 0.05] }
            : { r: radius + 4, opacity: agent.running ? 0.08 : 0 }
        }
        transition={breathing ? { duration: 3.6, repeat: Infinity, ease: "easeInOut" } : { duration: 0.8 }}
      />
      <motion.circle
        cx={at.x}
        cy={at.y}
        r={radius}
        style={{ fill: agent.running ? "var(--ink-2)" : "var(--idle-mark)", transition: "fill 0.8s" }}
      />
      <text
        x={at.x}
        y={at.y + radius + 18}
        textAnchor="middle"
        fill={agent.running ? INK : FAINT}
        fontSize={agent.role === "worker" ? 11 : 13}
        paintOrder="stroke"
        stroke="var(--canvas)"
        strokeWidth={5}
        strokeLinejoin="round"
      >
        {localizeShowAgentLabel(agent, locale)}
      </text>
    </motion.g>
  );
}

function measure(d: string): { length: number; at: (t: number) => DOMPoint } {
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", d);
  const length = path.getTotalLength();
  return { length, at: (t) => path.getPointAtLength(t * length) };
}

function Travel(p: { mark: Extract<SceneMark, { kind: "travel" }>; reduced: boolean; onDone: (id: number) => void }) {
  const { mark, reduced, onDone } = p;
  const progress = useMotionValue(0);
  const path = useMemo(() => measure(mark.d), [mark.d]);
  const cx = useTransform(progress, (t) => (reduced ? mark.end.x : path.at(t).x));
  const cy = useTransform(progress, (t) => (reduced ? mark.end.y : path.at(t).y));
  const trace = mark.tone === "trace";
  const peak = trace ? 0.45 : 0.9;
  const opacity = useTransform(progress, [0, 0.12, 0.8, 1], [0, peak, peak, 0]);
  useEffect(() => {
    const controls = animate(progress, 1, {
      duration: reduced ? 1.2 : mark.seconds,
      ease: [0.4, 0, 0.2, 1],
      onComplete: () => onDone(mark.id),
    });
    return () => controls.stop();
  }, [progress, mark, reduced, onDone]);
  return <motion.circle r={trace ? 2 : 4} fill={TONE_COLOR[mark.tone]} cx={cx} cy={cy} style={{ opacity }} />;
}

const Mark = memo(function Mark(p: { mark: SceneMark; reduced: boolean; onDone: (id: number) => void }) {
  const { mark, reduced, onDone } = p;
  const { locale } = useLocale();
  if (mark.kind === "travel") return <Travel mark={mark} reduced={reduced} onDone={onDone} />;
  if (mark.kind === "spark") {
    const rad = (mark.angle * Math.PI) / 180;
    const reach = reduced ? 12 : 26;
    return (
      <motion.circle
        r={1.6}
        fill={INK}
        initial={{ cx: mark.at.x + Math.cos(rad) * 12, cy: mark.at.y + Math.sin(rad) * 12, opacity: 0.7 }}
        animate={{ cx: mark.at.x + Math.cos(rad) * reach, cy: mark.at.y + Math.sin(rad) * reach, opacity: 0 }}
        transition={{ duration: 0.9, ease: "easeOut" }}
        onAnimationComplete={() => onDone(mark.id)}
      />
    );
  }
  const color = mark.accepted ? VERDICT_COLOR.accepted : VERDICT_COLOR.rejected;
  return (
    <g>
      <motion.circle
        cx={mark.at.x}
        cy={mark.at.y}
        fill="none"
        stroke={color}
        strokeWidth={2}
        initial={{ r: 8, opacity: 0.8 }}
        animate={{ r: reduced ? 8 : 34, opacity: 0 }}
        transition={{ duration: 2.2, ease: "easeOut", delay: 0.6 }}
      />
      <motion.text
        x={mark.at.x}
        y={mark.at.y - 20}
        textAnchor="middle"
        fontSize={13}
        fill={INK}
        initial={{ opacity: 0 }}
        animate={{ opacity: [0, 1, 1, 0] }}
        transition={{ duration: 3.2, times: [0, 0.2, 0.75, 1], delay: 0.6 }}
        onAnimationComplete={() => onDone(mark.id)}
      >
        {verdictLabel(mark.verdict, locale)}
      </motion.text>
    </g>
  );
});
