import {
  AlertTriangle,
  CheckCircle2,
  ChevronRight,
  Link2,
  Lock,
  ShieldAlert,
  ShieldCheck,
} from "lucide-react";
import { useMemo, useState, type ReactNode } from "react";

import {
  canSubmitWildFileAssociation,
  consistencyIssueCount,
  formatBytes,
  initialWildFileSelection,
  isScanClean,
  registryReadOnlyNotice,
  toggleWildFileSelection,
  type CoverageFeatureSummary,
  type FeatureCoverageResponse,
  type WildFileFinding,
} from "../../featureCoverage";
import { Card, CardHeader, FOCUS_RING, StartTruncatedPath, cx, tr, useLocale } from "../ui";

export function WildFileScanPanel({
  data,
  actionError,
  actionNotice,
  onAssociate,
}: {
  data: FeatureCoverageResponse;
  actionError: string | null;
  actionNotice: string | null;
  onAssociate: (path: string, featureIds: string[]) => Promise<void>;
}) {
  const { locale } = useLocale();
  const { report, features } = data;
  const { counts } = report;
  const clean = isScanClean(report);
  const consistencyIssues = consistencyIssueCount(report.consistency);
  const readOnlyNotice = registryReadOnlyNotice(data);
  const registryWritable = readOnlyNotice === null;

  return (
    <div className="flex flex-col gap-3">
      <Card className="px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
          <span
            className={cx(
              "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-medium",
              clean ? "bg-ok-tint text-success" : "bg-wait-tint text-warning",
            )}
          >
            {clean ? <ShieldCheck size={12} /> : <AlertTriangle size={12} />}
            {clean ? tr(locale, "无漂移", "Zero drift") : tr(locale, "需要处理", "Needs a look")}
          </span>
          <span className="tnum text-caption text-muted-foreground">
            {tr(
              locale,
              `${counts.covered}/${counts.in_scope} 个文件已关联能力 · ${counts.unassociated_wild} 个未关联 · ${counts.stale_references} 个失效引用 · ${counts.multi_feature_files} 个多能力共享`,
              `${counts.covered}/${counts.in_scope} files linked · ${counts.unassociated_wild} unlinked · ${counts.stale_references} stale · ${counts.multi_feature_files} shared`,
            )}
          </span>
        </div>
        {readOnlyNotice && counts.unassociated_wild > 0 && (
          <p
            role="status"
            data-testid="registry-read-only-banner"
            className="mt-2 flex items-start gap-2 text-caption text-warning"
            title={readOnlyNotice}
          >
            <Lock size={13} className="mt-px shrink-0" aria-hidden="true" />
            {tr(
              locale,
              "此服务器的 registry 为只读：请在可写的仓库副本中关联文件后重新部署。",
              "This server's registry is read-only: link files in a writable checkout and deploy again.",
            )}
          </p>
        )}
        {actionError && (
          <p className="mt-2 flex items-start gap-2 text-caption text-destructive">
            <ShieldAlert size={13} className="mt-px shrink-0" aria-hidden="true" />
            {actionError}
          </p>
        )}
        {actionNotice && (
          <p className="mt-2 flex items-start gap-2 text-caption text-success">
            <CheckCircle2 size={13} className="mt-px shrink-0" aria-hidden="true" />
            {actionNotice}
          </p>
        )}
      </Card>

      {report.unassociated_files.length > 0 && (
        <Card>
          <CardHeader
            title={tr(locale, "未关联文件（野文件）", "Unlinked (wild) files")}
            meta={<span className="tnum">{report.unassociated_files.length}</span>}
          />
          <div className="divide-y divide-surface-border">
            {report.unassociated_files.map((finding) => (
              <WildFileRow
                key={finding.path}
                finding={finding}
                features={features}
                registryWritable={registryWritable}
                onAssociate={onAssociate}
              />
            ))}
          </div>
        </Card>
      )}

      {report.stale_references.length > 0 && (
        <Card>
          <CardHeader
            title={tr(locale, "失效的文件引用", "Stale file references")}
            meta={<span className="tnum">{report.stale_references.length}</span>}
          />
          <ul className="divide-y divide-surface-border">
            {report.stale_references.map((s) => (
              <li key={s.path} className="space-y-1 px-4 py-2.5">
                <StartTruncatedPath
                  path={s.path}
                  className="font-mono text-label font-medium text-destructive"
                />
                <p className="text-micro text-muted-foreground">
                  {tr(locale, "引用方：", "Named by: ")}
                  <span className="font-mono text-foreground">
                    {s.referencing_features.join(", ")}
                  </span>
                </p>
                {s.rename_candidates.length > 0 && (
                  <p className="text-micro text-faint-foreground">
                    {tr(locale, "可能的新路径：", "Possibly renamed to: ")}
                    <span className="font-mono">{s.rename_candidates.join(", ")}</span>
                  </p>
                )}
              </li>
            ))}
          </ul>
        </Card>
      )}

      {consistencyIssues > 0 && (
        <Card>
          <CardHeader
            title={tr(locale, "能力图一致性问题", "Graph consistency issues")}
            meta={<span className="tnum text-destructive">{consistencyIssues}</span>}
          />
          <ul className="space-y-1 px-4 py-2.5 font-mono text-micro text-destructive">
            {[
              ...report.consistency.orphan_features.map((x) => `orphan: ${x}`),
              ...report.consistency.dangling_relations.map((x) => `dangling: ${x}`),
              ...report.consistency.self_links.map((x) => `self-link: ${x}`),
              ...report.consistency.cycle_errors.map((x) => `cycle: ${x}`),
              ...report.consistency.duplicate_feature_ids.map((x) => `duplicate: ${x}`),
              ...report.consistency.invalid_paths.map((x) => `invalid-path: ${x}`),
            ].map((line) => (
              <li key={line} className="break-all">
                {line}
              </li>
            ))}
          </ul>
        </Card>
      )}

      <Disclosure
        title={tr(locale, "显式排除", "Explicit exclusions")}
        meta={tr(
          locale,
          `${report.excluded_files.length} 个文件 · ${report.boundary.exclusions.length} 条规则`,
          `${report.excluded_files.length} file${report.excluded_files.length === 1 ? "" : "s"} · ${report.boundary.exclusions.length} rule${report.boundary.exclusions.length === 1 ? "" : "s"}`,
        )}
      >
        {report.boundary.description && (
          <p className="text-caption text-muted-foreground">{report.boundary.description}</p>
        )}
        {report.excluded_files.length > 0 && (
          <ul className="space-y-1">
            {report.excluded_files.map((item) => (
              <li
                key={`${item.rule_id}:${item.path}`}
                className="flex flex-wrap items-baseline gap-x-2 text-micro"
              >
                <StartTruncatedPath
                  path={item.path}
                  className="max-w-full font-mono text-foreground"
                />
                <span className="text-faint-foreground">{item.reason}</span>
              </li>
            ))}
          </ul>
        )}
        <ul className="grid grid-cols-1 gap-1 md:grid-cols-2">
          {report.boundary.exclusions.map((r) => (
            <li key={r.id} className="text-micro text-muted-foreground">
              <span className="font-mono text-foreground">{r.pattern}</span> — {r.reason}
            </li>
          ))}
        </ul>
      </Disclosure>
    </div>
  );
}

function Disclosure({
  title,
  meta,
  children,
}: {
  title: string;
  meta: string;
  children: ReactNode;
}) {
  return (
    <details className="group rounded-card bg-surface shadow-card">
      <summary
        className={cx(
          "flex cursor-pointer list-none items-center gap-2 rounded-card px-4 py-2.5 [&::-webkit-details-marker]:hidden",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={13}
          aria-hidden="true"
          className="shrink-0 text-faint-foreground transition-transform group-open:rotate-90"
        />
        <span className="text-label font-medium text-foreground">{title}</span>
        <span className="tnum ml-auto text-caption text-faint-foreground">{meta}</span>
      </summary>
      <div className="space-y-2.5 border-t border-surface-border px-4 py-3">{children}</div>
    </details>
  );
}

function WildFileRow({
  finding,
  features,
  registryWritable,
  onAssociate,
}: {
  finding: WildFileFinding;
  features: CoverageFeatureSummary[];
  registryWritable: boolean;
  onAssociate: (path: string, featureIds: string[]) => Promise<void>;
}) {
  const { locale } = useLocale();
  const [selected, setSelected] = useState<string[]>(() => initialWildFileSelection(finding));
  const [filter, setFilter] = useState("");
  const [saving, setSaving] = useState(false);

  const toggle = (fid: string) => setSelected((prev) => toggleWildFileSelection(prev, fid));
  const filteredFeatures = useMemo(() => {
    const q = filter.trim().toLowerCase();
    return q
      ? features.filter(
          (f) =>
            f.id.toLowerCase().includes(q) ||
            f.title.toLowerCase().includes(q) ||
            f.summary.toLowerCase().includes(q),
        )
      : features;
  }, [features, filter]);

  const canSubmit = canSubmitWildFileAssociation(selected, saving, registryWritable);
  const submit = async () => {
    if (!canSubmit) return;
    setSaving(true);
    try {
      await onAssociate(finding.path, selected);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="space-y-2 px-4 py-3">
      <div className="flex flex-wrap items-center gap-2">
        <StartTruncatedPath
          path={finding.path}
          className="max-w-full font-mono text-label font-semibold text-foreground"
        />
        <span className="rounded-chip bg-wait-tint px-1.5 py-px text-micro text-warning">
          {finding.tracked ? "git-tracked" : "untracked"}
        </span>
        <span className="tnum text-micro text-faint-foreground">
          {formatBytes(finding.size_bytes)}
        </span>
      </div>
      <p className="text-caption text-muted-foreground">{finding.reason}</p>
      {finding.evidence.length > 0 && (
        <p className="break-all font-mono text-micro text-faint-foreground">
          {finding.evidence.join(" · ")}
        </p>
      )}

      {!registryWritable ? (
        finding.suggested_features.length > 0 && (
          <p className="text-micro text-muted-foreground">
            {tr(locale, "建议关联：", "Suggested: ")}
            <span className="font-mono text-foreground">
              {finding.suggested_features.join(", ")}
            </span>
          </p>
        )
      ) : (
        <>
          {finding.suggested_features.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5 text-micro">
              <span className="text-faint-foreground">{tr(locale, "建议：", "Suggested:")}</span>
              {finding.suggested_features.map((fid) => {
                const active = selected.includes(fid);
                return (
                  <button
                    key={fid}
                    type="button"
                    onClick={() => toggle(fid)}
                    aria-pressed={active}
                    className={cx(
                      "rounded-chip px-2 py-0.5 font-mono transition-colors",
                      FOCUS_RING,
                      active
                        ? "bg-surface-selected font-medium text-foreground ring-1 ring-foreground/25"
                        : "bg-muted text-muted-foreground hover:text-foreground",
                    )}
                  >
                    {active ? "✓ " : "+ "}
                    {fid}
                  </button>
                );
              })}
            </div>
          )}
          <div className="flex flex-col gap-2 rounded-control border border-surface-border bg-page-canvas p-2.5">
            <div className="flex flex-wrap items-center gap-2">
              <input
                type="search"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder={tr(
                  locale,
                  "筛选要关联的能力（可多选）…",
                  "Filter features to link (many allowed)…",
                )}
                aria-label={tr(
                  locale,
                  `为 ${finding.path} 筛选能力`,
                  `Filter features for ${finding.path}`,
                )}
                className={cx(
                  "h-7 min-w-0 flex-1 basis-48 rounded-control border border-surface-border bg-surface px-2.5 text-caption text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING,
                )}
              />
              <button
                type="button"
                disabled={!canSubmit}
                onClick={() => void submit()}
                className={cx(
                  "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-foreground px-2.5 " +
                    "text-caption font-medium text-background transition-opacity hover:opacity-90 " +
                    "disabled:opacity-40",
                  FOCUS_RING,
                )}
              >
                <Link2 size={12} aria-hidden="true" />
                {saving
                  ? tr(locale, "关联中…", "Linking…")
                  : tr(
                      locale,
                      `关联所选（${selected.length}）`,
                      `Link selected (${selected.length})`,
                    )}
              </button>
            </div>
            <div className="flex max-h-28 flex-wrap gap-1 overflow-y-auto pt-0.5">
              {filteredFeatures.map((f) => {
                const checked = selected.includes(f.id);
                return (
                  <button
                    key={f.id}
                    type="button"
                    onClick={() => toggle(f.id)}
                    aria-pressed={checked}
                    title={`${f.title} — ${f.summary}`}
                    className={cx(
                      "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro transition-colors",
                      FOCUS_RING,
                      checked
                        ? "bg-ok-tint font-medium text-success ring-1 ring-success/30"
                        : "bg-surface text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                    )}
                  >
                    <span>{checked ? "✓" : "+"}</span>
                    <span className="font-mono">{f.id}</span>
                  </button>
                );
              })}
            </div>
          </div>
        </>
      )}
    </div>
  );
}
