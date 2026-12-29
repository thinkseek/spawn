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
  initialWildFileSelection,
  isScanClean,
  registryReadOnlyNotice,
  toggleWildFileSelection,
  type CoverageFeatureSummary,
  type FeatureCoverageResponse,
  type WildFileFinding,
} from "../../featureCoverage";
import { formatBytes } from "../../validated";
import {
  BTN_PRIMARY,
  Card,
  CardHeader,
  FOCUS_RING,
  StartTruncatedPath,
  ToneChip,
  cx,
  useLocale,
} from "../ui";

export function WildFileScanPanel(p: {
  data: FeatureCoverageResponse;
  actionError: string | null;
  actionNotice: string | null;
  onAssociate: (path: string, featureIds: string[]) => Promise<void>;
  readOnly?: boolean;
}) {
  const { data, actionError, actionNotice, onAssociate, readOnly = true } = p;
  const { t } = useLocale();
  const { report, features } = data;
  const { counts } = report;
  const clean = isScanClean(report);
  const consistencyIssues = consistencyIssueCount(report.consistency);
  const readOnlyNotice = registryReadOnlyNotice(data);
  const registryWritable = readOnlyNotice === null && !readOnly;
  const consistencyLines = useMemo(
    () =>
      consistencyIssues === 0
        ? []
        : [
            ...report.consistency.orphan_features.map((x) => `orphan: ${x}`),
            ...report.consistency.dangling_relations.map((x) => `dangling: ${x}`),
            ...report.consistency.self_links.map((x) => `self-link: ${x}`),
            ...report.consistency.cycle_errors.map((x) => `cycle: ${x}`),
            ...report.consistency.duplicate_feature_ids.map((x) => `duplicate: ${x}`),
            ...report.consistency.invalid_paths.map((x) => `invalid-path: ${x}`),
          ],
    [report.consistency, consistencyIssues],
  );

  const notice = (key: string, cls: string, icon: ReactNode, text: string, extra?: Record<string, string>) => (
    <p key={key} {...extra} className={cx("mt-2 flex items-start gap-2 text-caption", cls)}>
      {icon}
      {text}
    </p>
  );

  return (
    <div className="flex flex-col gap-3">
      <Card className="px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
          <ToneChip tone={clean ? "ok" : "warn"} className="px-2 py-0.5">
            {clean ? <ShieldCheck size={12} /> : <AlertTriangle size={12} />}
            {clean ? t("无漂移", "Zero drift") : t("需要处理", "Needs a look")}
          </ToneChip>
          <span className="tnum text-caption text-muted-foreground">
            {t(
              `${counts.covered}/${counts.in_scope} 个文件已关联能力 · ${counts.unassociated_wild} 个未关联 · ${counts.stale_references} 个失效引用 · ${counts.multi_feature_files} 个多能力共享`,
              `${counts.covered}/${counts.in_scope} files linked · ${counts.unassociated_wild} unlinked · ${counts.stale_references} stale · ${counts.multi_feature_files} shared`,
            )}
          </span>
        </div>
        {readOnlyNotice &&
          counts.unassociated_wild > 0 &&
          notice(
            "ro",
            "text-warning",
            <Lock size={13} className="mt-px shrink-0" aria-hidden="true" />,
            t(
              "此服务器的 registry 为只读：请在可写的仓库副本中关联文件后重新部署。",
              "This server's registry is read-only: link files in a writable checkout and deploy again.",
            ),
            { role: "status", "data-testid": "registry-read-only-banner", title: readOnlyNotice },
          )}
        {actionError &&
          notice("err", "text-destructive", <ShieldAlert size={13} className="mt-px shrink-0" aria-hidden="true" />, actionError)}
        {actionNotice &&
          notice("ok", "text-success", <CheckCircle2 size={13} className="mt-px shrink-0" aria-hidden="true" />, actionNotice)}
      </Card>

      {report.unassociated_files.length > 0 && (
        <Card>
          <CardHeader
            title={t("未关联文件（野文件）", "Unlinked (wild) files")}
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
            title={t("失效的文件引用", "Stale file references")}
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
                  {t("引用方：", "Named by: ")}
                  <span className="font-mono text-foreground">{s.referencing_features.join(", ")}</span>
                </p>
                {s.rename_candidates.length > 0 && (
                  <p className="text-micro text-faint-foreground">
                    {t("可能的新路径：", "Possibly renamed to: ")}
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
            title={t("能力图一致性问题", "Graph consistency issues")}
            meta={<span className="tnum text-destructive">{consistencyIssues}</span>}
          />
          <ul className="space-y-1 px-4 py-2.5 font-mono text-micro text-destructive">
            {consistencyLines.map((line) => (
              <li key={line} className="break-all">
                {line}
              </li>
            ))}
          </ul>
        </Card>
      )}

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
          <span className="text-label font-medium text-foreground">
            {t("显式排除", "Explicit exclusions")}
          </span>
          <span className="tnum ml-auto text-caption text-faint-foreground">
            {t(
              `${report.excluded_files.length} 个文件 · ${report.boundary.exclusions.length} 条规则`,
              `${report.excluded_files.length} file${report.excluded_files.length === 1 ? "" : "s"} · ${report.boundary.exclusions.length} rule${report.boundary.exclusions.length === 1 ? "" : "s"}`,
            )}
          </span>
        </summary>
        <div className="space-y-2.5 border-t border-surface-border px-4 py-3">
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
                  <StartTruncatedPath path={item.path} className="max-w-full font-mono text-foreground" />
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
        </div>
      </details>
    </div>
  );
}

function WildFileRow(p: {
  finding: WildFileFinding;
  features: CoverageFeatureSummary[];
  registryWritable: boolean;
  onAssociate: (path: string, featureIds: string[]) => Promise<void>;
}) {
  const { finding, features, registryWritable, onAssociate } = p;
  const { t } = useLocale();
  const [selected, setSelected] = useState<string[]>(() => initialWildFileSelection(finding));
  const [filter, setFilter] = useState("");
  const [saving, setSaving] = useState(false);

  const toggle = (fid: string) => setSelected((prev) => toggleWildFileSelection(prev, fid));
  const selectedSet = useMemo(() => new Set(selected), [selected]);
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

  const renderToggle = (id: string, activeClass: string, idleClass: string, title?: string) => {
    const active = selectedSet.has(id);
    return (
      <button
        key={id}
        type="button"
        onClick={() => toggle(id)}
        aria-pressed={active}
        title={title}
        className={cx(
          "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 font-mono text-micro transition-colors",
          FOCUS_RING,
          active ? activeClass : idleClass,
        )}
      >
        <span>{active ? "✓" : "+"}</span>
        <span>{id}</span>
      </button>
    );
  };

  return (
    <div className="space-y-2 px-4 py-3">
      <div className="flex flex-wrap items-center gap-2">
        <StartTruncatedPath
          path={finding.path}
          className="max-w-full font-mono text-label font-semibold text-foreground"
        />
        <ToneChip tone="warn" className="font-normal">
          {finding.tracked ? t("已纳入 Git", "git-tracked") : t("未跟踪", "untracked")}
        </ToneChip>
        <span className="tnum text-micro text-faint-foreground">{formatBytes(finding.size_bytes, 1024)}</span>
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
            {t("建议关联：", "Suggested: ")}
            <span className="font-mono text-foreground">{finding.suggested_features.join(", ")}</span>
          </p>
        )
      ) : (
        <>
          {finding.suggested_features.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5 text-micro">
              <span className="text-faint-foreground">{t("建议：", "Suggested:")}</span>
              {finding.suggested_features.map((fid) =>
                renderToggle(
                  fid,
                  "bg-surface-selected font-medium text-foreground ring-1 ring-foreground/25",
                  "bg-muted text-muted-foreground hover:text-foreground",
                ),
              )}
            </div>
          )}
          <div className="flex flex-col gap-2 rounded-control border border-surface-border bg-page-canvas p-2.5">
            <div className="flex flex-wrap items-center gap-2">
              <input
                type="search"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder={t("筛选要关联的能力（可多选）…", "Filter features to link (many allowed)…")}
                aria-label={t(`为 ${finding.path} 筛选能力`, `Filter features for ${finding.path}`)}
                className={cx(
                  "h-7 min-w-0 flex-1 basis-48 rounded-control border border-surface-border bg-surface px-2.5 text-caption text-foreground placeholder:text-faint-foreground",
                  FOCUS_RING,
                )}
              />
              <button
                type="button"
                disabled={!canSubmit}
                onClick={() => void submit()}
                className={cx(BTN_PRIMARY, "h-7 px-2.5 font-medium", FOCUS_RING)}
              >
                <Link2 size={12} aria-hidden="true" />
                {saving
                  ? t("关联中…", "Linking…")
                  : t(`关联所选（${selected.length}）`, `Link selected (${selected.length})`)}
              </button>
            </div>
            <div className="flex max-h-28 flex-wrap gap-1 overflow-y-auto pt-0.5">
              {filteredFeatures.map((f) =>
                renderToggle(
                  f.id,
                  "bg-ok-tint font-medium text-success ring-1 ring-success/30",
                  "bg-surface text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  `${f.title} — ${f.summary}`,
                ),
              )}
            </div>
          </div>
        </>
      )}
    </div>
  );
}
