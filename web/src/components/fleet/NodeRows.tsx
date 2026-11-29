import { readApi, usePoll } from "../../api";
import type { NodeRow } from "../../nodes";
import {
  buildShaBadge,
  capacityText,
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
import { cx } from "../ui";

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

export interface NodeRowsProps {
  fleetNodes?: readonly NodeRow[];
  externalNodes?: { data: NodeRow[] | null; error: string | null };
}

/**
 * The nodes Spawn may use (multi-host P1 + spawn-node v1, `/api/nodes`): one compact row
 * per node, with live memory, storage/tmpfs, power and schedulability. Reuses
 * parent `externalNodes` when provided to avoid duplicate `/api/nodes` polling.
 */
export function NodeRows({ fleetNodes, externalNodes }: NodeRowsProps = {}) {
  if (externalNodes) {
    return <NodeRowsBody fleetNodes={fleetNodes} data={externalNodes.data} error={externalNodes.error} />;
  }
  return <PolledNodeRows fleetNodes={fleetNodes} />;
}

function PolledNodeRows({ fleetNodes }: { fleetNodes?: readonly NodeRow[] }) {
  const { data, error } = usePoll("nodes", fetchNodes, 30_000, { live: ["nodes"] });
  return <NodeRowsBody fleetNodes={fleetNodes} data={data} error={error} />;
}

function NodeRowsBody({
  fleetNodes,
  data,
  error,
}: {
  fleetNodes?: readonly NodeRow[];
  data: NodeRow[] | null;
  error: string | null;
}) {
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
      </div>
      <ul className="flex flex-col gap-1.5">
        {rows.map((node) => {
          const sha = buildShaBadge(node);
          const version = nodeVersionText(node);
          const memText =
            node.mem_available_bytes !== null && node.mem_bytes !== null
              ? `${capacityText(node.mem_available_bytes)}/${capacityText(node.mem_bytes)} mem`
              : node.mem_available_bytes !== null
                ? `${capacityText(node.mem_available_bytes)} free mem`
                : `${capacityText(node.mem_bytes)} mem`;
          const memTitle =
            node.mem_available_bytes !== null && node.mem_bytes !== null
              ? "available / total memory"
              : "memory";
          const storageText =
            node.disk_free_bytes !== null
              ? `${capacityText(node.disk_free_bytes)} free`
              : node.disk_total_bytes !== null
                ? `${capacityText(node.disk_total_bytes)} disk${node.tmpfs_free_bytes !== null ? ` · ${capacityText(node.tmpfs_free_bytes)} tmpfs` : ""}`
                : node.tmpfs_free_bytes !== null
                  ? `${capacityText(node.tmpfs_free_bytes)} tmpfs`
                  : "— free";
          const storageTitle =
            node.disk_free_bytes !== null
              ? "free disk of the node user's home"
              : node.disk_total_bytes !== null
                ? "total configured disk (free tmpfs when reported)"
                : node.tmpfs_free_bytes !== null
                  ? "free ephemeral tmpfs budget"
                  : "free disk";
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
              <span>{node.arch ?? "—"}</span>
              <span title="cores (the cgroup's limit)">{coresText(node)} cores</span>
              <span title={memTitle}>{memText}</span>
              <span title={storageTitle}>{storageText}</span>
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
