import { FileSearch, GitBranch, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";

import {
  INITIAL_COVERAGE_SCOPE,
  associateWildFile,
  fetchCoverageProjects,
  fetchFeatureCoverage,
  fetchFeatureTruth,
  runWildFileScan,
  isCurrentCoverageScope,
  nextCoverageScope,
  type CoverageProject,
  type CoverageScope,
  type FeatureCoverageResponse,
  type FeatureTruthResponse,
} from "../../featureCoverage";
import { relativeTime } from "../../format";
import { isAbortError } from "../../token";
import { BTN_PRIMARY, FOCUS_RING, chip, cx, useLocale } from "../ui";
import { DependencyTruthPanel } from "./DependencyTruthPanel";
import { WildFileScanPanel } from "./WildFileScanPanel";

type CoverageTab = "files" | "dependencies";

export function CoveragePage({ readOnly = true }: { readOnly?: boolean } = {}) {
  const { locale, t } = useLocale();
  const [tab, setTab] = useState<CoverageTab>("files");
  const [scope, setScope] = useState<CoverageScope>(INITIAL_COVERAGE_SCOPE);
  const scopeRef = useRef<CoverageScope>(INITIAL_COVERAGE_SCOPE);
  const truthAbortRef = useRef<AbortController | null>(null);
  const truthSeqRef = useRef(0);
  const mutationSeqRef = useRef(0);
  const [projects, setProjects] = useState<CoverageProject[]>([]);
  const [shown, setShown] = useState<{ scope: CoverageScope; data: FeatureCoverageResponse } | null>(null);
  const [truthShown, setTruthShown] = useState<{ scope: CoverageScope; data: FeatureTruthResponse } | null>(null);
  const [truthLoading, setTruthLoading] = useState(true);
  const [truthError, setTruthError] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [scanning, setScanning] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);

  const data = shown && isCurrentCoverageScope(shown.scope, scope) ? shown.data : null;
  const truthData =
    truthShown && isCurrentCoverageScope(truthShown.scope, scope) ? truthShown.data : null;

  const loadTruthForScope = useCallback((target: CoverageScope, signal?: AbortSignal) => {
    truthAbortRef.current?.abort();
    const controller = new AbortController();
    truthAbortRef.current = controller;
    const onExternalAbort = () => controller.abort();
    if (signal?.aborted) controller.abort();
    else signal?.addEventListener("abort", onExternalAbort, { once: true });
    const seq = ++truthSeqRef.current;
    const isCurrent = () =>
      !controller.signal.aborted &&
      seq === truthSeqRef.current &&
      isCurrentCoverageScope(target, scopeRef.current);
    setTruthLoading(true);
    setTruthError(null);
    void fetchFeatureTruth(controller.signal, target.mission)
      .then((next) => {
        if (!isCurrent()) return;
        setTruthShown({ scope: target, data: next });
        setTruthError(null);
        setTruthLoading(false);
      })
      .catch((cause) => {
        if (!isCurrent() || isAbortError(cause)) return;
        setTruthError(cause instanceof Error ? cause.message : t("依赖真值加载失败", "Failed to load dependency truth"));
        setTruthLoading(false);
      })
      .finally(() => {
        signal?.removeEventListener("abort", onExternalAbort);
        if (truthAbortRef.current === controller) truthAbortRef.current = null;
      });
  }, [t]);

  useEffect(() => {
    const controller = new AbortController();
    void fetchCoverageProjects(controller.signal).then(setProjects).catch(() => setProjects([]));
    return () => controller.abort();
  }, []);

  useEffect(
    () => () => {
      mutationSeqRef.current += 1;
      truthSeqRef.current += 1;
      truthAbortRef.current?.abort();
      truthAbortRef.current = null;
    },
    [],
  );

  const selectMission = useCallback((next: number | null) => {
    const nextScope = nextCoverageScope(scopeRef.current, next);
    scopeRef.current = nextScope;
    mutationSeqRef.current += 1;
    truthSeqRef.current += 1;
    truthAbortRef.current?.abort();
    truthAbortRef.current = null;
    setScope(nextScope);
    setShown(null);
    setTruthShown(null);
    setTruthError(null);
    setTruthLoading(true);
    setScanning(false);
    setLoadError(null);
    setActionError(null);
    setActionNotice(null);
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    const started = scope;
    void fetchFeatureCoverage(controller.signal, started.mission)
      .then((next) => {
        if (!isCurrentCoverageScope(started, scopeRef.current)) return;
        setShown({ scope: started, data: next });
        setLoadError(null);
      })
      .catch((cause) => {
        if (isAbortError(cause) || !isCurrentCoverageScope(started, scopeRef.current)) return;
        setLoadError(cause instanceof Error ? cause.message : t("覆盖率加载失败", "Failed to load coverage"));
      });
    loadTruthForScope(started, controller.signal);
    return () => controller.abort();
  }, [scope, loadTruthForScope]);

  const runMutation = useCallback(
    async (
      op: (mission: number | null) => Promise<FeatureCoverageResponse>,
      errText: string,
      trackScan = false,
      notice?: string,
    ) => {
      if (readOnly) return;
      const started = scopeRef.current;
      const seq = ++mutationSeqRef.current;
      const isCurrentMutation = () =>
        seq === mutationSeqRef.current && isCurrentCoverageScope(started, scopeRef.current);
      if (trackScan) setScanning(true);
      else setScanning(false);
      setActionError(null);
      setActionNotice(null);
      try {
        const next = await op(started.mission);
        if (!isCurrentMutation()) return;
        setShown({ scope: started, data: next });
        setLoadError(null);
        if (notice) setActionNotice(notice);
        loadTruthForScope(started);
      } catch (cause) {
        if (isCurrentMutation())
          setActionError(cause instanceof Error ? cause.message : errText);
      } finally {
        if (trackScan && isCurrentMutation()) setScanning(false);
      }
    },
    [loadTruthForScope, readOnly],
  );

  const handleScan = useCallback(() => {
    if (readOnly) return;
    return runMutation((m) => runWildFileScan(undefined, m), "Scan failed", true);
  }, [readOnly, runMutation]);
  const handleAssociate = useCallback(
    (path: string, ids: string[]) => {
      if (readOnly) return Promise.resolve();
      return runMutation(
        (m) => associateWildFile(path, ids, undefined, m),
        "Association failed",
        false,
        t(`已将 ${path} 关联到 ${ids.join(", ")}`, `Linked ${path} to ${ids.join(", ")}`),
      );
    },
    [readOnly, runMutation, t],
  );

  const wild = data?.report.counts.unassociated_wild ?? null;
  const truthOpen = truthData ? truthData.counts.enforced_violations + truthData.counts.warn : null;
  const tabs: Array<[CoverageTab, typeof FileSearch, string, number | null]> = [
    ["files", FileSearch, t("文件覆盖", "File coverage"), wild],
    ["dependencies", GitBranch, t("依赖真值校验", "Dependency checks"), truthOpen],
  ];

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2 px-4 pt-3 pb-2 sm:px-5">
        <div className="flex items-center gap-1" role="tablist" aria-label={t("覆盖视图", "Coverage view")}>
          {tabs.map(([id, Icon, label, count]) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={tab === id}
              onClick={() => setTab(id)}
              className={cx(chip(tab === id), FOCUS_RING)}
            >
              <Icon size={13} aria-hidden="true" />
              {label}
              {count !== null && count > 0 && <span className="tnum text-warning">{count}</span>}
            </button>
          ))}
        </div>
        {projects.length > 0 && (
          <select
            aria-label={t("项目", "Project")}
            data-testid="coverage-project-select"
            value={scope.mission === null ? "" : String(scope.mission)}
            onChange={(e) => selectMission(e.target.value === "" ? null : Number(e.target.value))}
            className={cx(
              "h-7 max-w-[14rem] min-w-0 truncate rounded-control bg-surface px-2 text-caption text-foreground shadow-hairline pointer-coarse:h-10",
              FOCUS_RING,
            )}
          >
            <option value="">{t("默认项目（本服务器）", "Default project (this server)")}</option>
            {projects.map((p) => (
              <option key={p.mission} value={String(p.mission)} title={p.registry}>
                {p.label}
              </option>
            ))}
          </select>
        )}
        <div className="ml-auto flex items-center gap-2">
          {data && data.report.scanned_at_ms > 0 && (
            <span className="tnum text-caption text-faint-foreground">
              {t(`扫描于 ${relativeTime(data.report.scanned_at_ms, locale)}`, `Scanned ${relativeTime(data.report.scanned_at_ms, locale)}`)}
            </span>
          )}
          {data && tab === "files" && !readOnly && (
            <button
              type="button"
              onClick={() => void handleScan()}
              disabled={scanning}
              className={cx(BTN_PRIMARY, "h-7 px-2.5 font-medium pointer-coarse:h-10", FOCUS_RING)}
            >
              <RefreshCw size={12} aria-hidden="true" className={cx(scanning && "animate-spin")} />
              {scanning ? t("扫描中…", "Scanning…") : t("重新扫描", "Scan")}
            </button>
          )}
        </div>
      </div>

      {!data ? (
        <div className="grid flex-1 place-items-center px-6 text-label text-muted-foreground">
          {loadError
            ? t(`无法读取文件覆盖：${loadError}`, `File coverage could not be loaded: ${loadError}`)
            : t("正在读取文件覆盖…", "Loading file coverage…")}
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto max-w-[1440px] px-4 pb-6 sm:px-5">
            {tab === "files" ? (
              <WildFileScanPanel
                key={scope.epoch}
                data={data}
                actionError={actionError}
                actionNotice={actionNotice}
                onAssociate={handleAssociate}
                readOnly={readOnly}
              />
            ) : (
              <DependencyTruthPanel
                key={`truth-${scope.epoch}`}
                data={truthData}
                loading={truthLoading}
                error={truthError}
                onRetry={() => loadTruthForScope(scopeRef.current)}
              />
            )}
          </div>
        </div>
      )}
    </div>
  );
}
