import { readApi, usePoll } from "../../api";
import type { NodeRow } from "../../nodes";
import {
  buildShaBadge,
  coresText,
  mergeNodeRows,
  nodeVersionText,
  normalizeNodes,
  powerText,
  powerTone,
  reachText,
  viaText,
} from "../../nodes";
import { absoluteTitle, relativeTime } from "../../format";
import { diskSpace, formatMemBytes, formatPct, usedOfTotalText } from "../../hardware";
import { cx, tr, useLocale } from "../ui";

const STATE_TONE: Record<NodeRow["state"], string> = {
  live: "text-success",
  lost: "text-destructive",
  drained: "text-warning",
};

const POWER_TONE = {
  ok: "text-muted-foreground",
  draining: "text-warning",
  low: "text-destructive",
} as const;

const fetchNodes = (signal: AbortSignal) => readApi("/api/nodes", signal, normalizeNodes);

/** Memory as a row says it: "604G/1.9T (31.6%) mem", "1.9T mem", or null unread. */
function memText(node: NodeRow): string | null {
  if (node.mem_bytes === null) return null;
  if (node.mem_used_bytes === null) return `${formatMemBytes(node.mem_bytes)} mem`;
  const pct = node.mem_used_pct !== null ? ` (${formatPct(node.mem_used_pct)})` : "";
  return `${usedOfTotalText(node.mem_used_bytes, node.mem_bytes).replace(" / ", "/")}${pct} mem`;
}

/** Disk as a row says it: "120G free" (heartbeat), "3.4T disk" (v1 nodes
 * report capacity only), or null when neither is known. */
function diskText(node: NodeRow): string | null {
  const space = diskSpace(node.disk_free_bytes, node.disk_total_bytes);
  if (space === null) return null;
  return space.kind === "free" ? `${formatMemBytes(space.free_bytes)} free` : `${formatMemBytes(space.total_bytes)} disk`;
}

/**
 * The nodes Spawn may use (multi-host P1, `/api/nodes`): one compact row
 * per node, with its power (AC or battery, its charge, charging or not)
 * and the low-battery soft drain when it holds (issue #91). It polls only
 * while shown (the Fleet details open), and reads again on a node event of
 * the live stream. Nothing
 * shows while no node is joined; a read that failed says so, beside the
 * last rows read.
 */
export function NodeRows({ fleetNodes }: { fleetNodes?: readonly NodeRow[] } = {}) {
  const { locale } = useLocale();
  const { data, error } = usePoll("nodes", fetchNodes, 30_000, { live: ["nodes"] });
  const rows = mergeNodeRows(data, fleetNodes);
  if (!error && rows.length === 0) return null;
  return (
    <section aria-label="Nodes" className="rounded-card bg-surface px-4 py-3 shadow-card">
      <div className="mb-1.5 flex flex-wrap items-baseline gap-x-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        Nodes
        {error && (
          <span role="status" className="normal-case tracking-normal text-destructive">
            {rows.length > 0 ? `not updated: ${error}` : `could not be read: ${error}`}
          </span>
        )}
        <a
          href="#/hardware"
          className="ml-auto rounded-chip px-1 text-caption font-medium normal-case tracking-normal text-accent-ink hover:underline focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring"
          title={tr(locale, "各节点 CPU / 内存 / Token 曲线与硬件规格", "Per-node CPU / memory / token curves and hardware specs")}
        >
          {tr(locale, "查看硬件曲线 →", "Hardware →")}
        </a>
      </div>
      <ul className="flex flex-col gap-1.5">
        {rows.map((node) => {
          const sha = buildShaBadge(node);
          const version = nodeVersionText(node);
          const mem = memText(node);
          const disk = diskText(node);
          return (
            <li
              key={node.name}
              className="tnum flex flex-wrap items-center gap-x-3.5 gap-y-1 rounded-control bg-inset px-3 py-2 text-caption text-muted-foreground shadow-hairline transition-colors hover:bg-surface-hover"
            >
              <span className="min-w-[6rem] truncate font-medium text-foreground">{node.name}</span>
              <span
                className={cx("font-medium", STATE_TONE[node.state])}
                title={absoluteTitle(node.lost_since_ms)}
              >
                {node.state}
                {node.lost_since_ms !== null && ` ${relativeTime(node.lost_since_ms)}`}
              </span>
              <span
                className="rounded-chip bg-surface px-1.5 py-px text-micro font-medium uppercase tracking-[0.04em] shadow-hairline"
                title="how the primary reaches it (transport/mode)"
              >
                {reachText(node)}
              </span>
              {(version || sha) && (
                <span className="inline-flex items-baseline gap-1">
                  {version && (
                    <span
                      className="font-mono text-micro text-muted-foreground"
                      title={`node version ${node.node_version}`}
                    >
                      {version}
                    </span>
                  )}
                  {sha && (
                    <span
                      className="rounded-chip bg-surface px-1.5 py-px font-mono text-micro text-foreground shadow-hairline"
                      title={sha.full}
                    >
                      {sha.short}
                    </span>
                  )}
                </span>
              )}
              {viaText(node) && (
                <span className="truncate" title="the hops from the primary to the node, in order">
                  {viaText(node)}
                </span>
              )}
              <span title={node.os ?? undefined}>{node.arch ?? node.os ?? "—"}</span>
              <span title="cores (the cgroup's limit)">{coresText(node)} cores</span>
              {node.cpu_pct !== null && (
                <span title={node.load1 !== null ? `load1 ${node.load1.toFixed(2)}` : "CPU use"}>
                  {formatPct(node.cpu_pct)} cpu
                </span>
              )}
              <span title="memory: used/total (used %), or the total alone">{mem ?? "— mem"}</span>
              {disk && (
                <span
                  title={
                    node.disk_free_bytes !== null
                      ? "free disk of the node user's home"
                      : "disk capacity (this node reports no free space)"
                  }
                >
                  {disk}
                </span>
              )}
              {node.tmpfs_total_mb !== null && (
                <span title="tmpfs: free / total">
                  tmpfs{" "}
                  {node.tmpfs_free_mb !== null
                    ? `${formatMemBytes(node.tmpfs_free_mb * 1024 ** 2)}/${formatMemBytes(node.tmpfs_total_mb * 1024 ** 2)}`
                    : formatMemBytes(node.tmpfs_total_mb * 1024 ** 2)}
                </span>
              )}
              <span className="truncate">{node.gpu ?? "no GPU"}</span>
              {node.power && (
                <span
                  className={cx("font-medium", POWER_TONE[powerTone(node) ?? "ok"])}
                  title="power: AC or battery, its charge, charging or not, and the time left"
                >
                  {powerText(node)}
                </span>
              )}
              {node.low_battery_drain && (
                <span
                  className="rounded-sm bg-fail-tint px-1 text-micro font-medium uppercase tracking-[0.04em] text-destructive"
                  title="on battery at or under the low-battery threshold: no work is placed on it until it is plugged in (its state and the owner's drain are untouched)"
                >
                  low-battery drain
                </span>
              )}
              {node.schedulable !== null && (
                <span
                  className={cx(node.schedulable ? "text-success" : "text-warning")}
                  title={
                    node.effective_drained
                      ? "drained (by the owner, or the low-battery soft drain)"
                      : "whether work may be placed on it"
                  }
                >
                  {node.schedulable ? "schedulable" : "not schedulable"}
                </span>
              )}
              <span title={absoluteTitle(node.sampled_ms)}>
                {node.sampled_ms === null ? "not sampled yet" : `sampled ${relativeTime(node.sampled_ms)}`}
              </span>
            </li>
          );
        })}
      </ul>
    </section>
  );
}
