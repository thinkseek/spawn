import { FileSearch, GitBranch, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";

import {
  INITIAL_COVERAGE_SCOPE,
  isCurrentCoverageScope,
  nextCoverageScope,
  type CoverageProject,
  type CoverageScope,
  type FeatureCoverageResponse,
  type FeatureTruthResponse,
} from "../../featureCoverage";
import {
  associateWildFile,
  fetchCoverageProjects,
  fetchFeatureCoverage,
  fetchFeatureTruth,
  runWildFileScan,
} from "../../featureCoverageApi";
import { relativeTime } from "../../format";
import { FOCUS_RING, chip, cx, tr, useLocale } from "../ui";
import { DependencyTruthPanel } from "./DependencyTruthPanel";
import { WildFileScanPanel } from "./WildFileScanPanel";

type CoverageTab = "files" | "dependencies";

/** The Feature map's Coverage tab (`#/features/coverage`): which files no
 * capability names (with a one-click scan and linking), and whether the
 * code's dependencies match the declared relations. The server's default
 * project, or any mission with a configured `--features` registry. Every
 * result is scoped to the selection it was asked for: one that completes
 * after the project changed is discarded. */
export function CoveragePage() {
  const { locale } = useLocale();
  const [tab, setTab] = useState<CoverageTab>("files");
  // mission null: the server's default project (SPAWN_FEATURE_ROOT).
  const [scope, setScope] = useState<CoverageScope>(INITIAL_COVERAGE_SCOPE);
  const scopeRef = useRef<CoverageScope>(INITIAL_COVERAGE_SCOPE);
  const [projects, setProjects] = useState<CoverageProject[]>([]);
  const [shown, setShown] = useState<{ scope: CoverageScope; data: FeatureCoverageResponse } | null>(
    null,
  );
  const [truthShown, setTruthShown] = useState<{
    scope: CoverageScope;
    data: FeatureTruthResponse;
  } | null>(null);
  const [truthLoading, setTruthLoading] = useState(true);
  const [truthError, setTruthError] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [scanning, setScanning] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);
  const mission = scope.mission;
  // Only the current scope's report is ever drawn (or associated against).
  const data = shown && isCurrentCoverageScope(shown.scope, scope) ? shown.data : null;
  const truthData =
    truthShown && isCurrentCoverageScope(truthShown.scope, scope) ? truthShown.data : null;

  const loadTruthForScope = useCallback((target: CoverageScope, signal?: AbortSignal) => {
    setTruthLoading(true);
    setTruthError(null);
    void fetchFeatureTruth(signal ?? new AbortController().signal, target.mission)
      .then((next) => {
        if (!isCurrentCoverageScope(target, scopeRef.current)) return;
        setTruthShown({ scope: target, data: next });
        setTruthError(null);
        setTruthLoading(false);
      })
      .catch((cause) => {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        if (!isCurrentCoverageScope(target, scopeRef.current)) return;
        setTruthError(cause instanceof Error ? cause.message : "Failed to load dependency truth");
        setTruthLoading(false);
      });
  }, []);

  // The project list is a convenience: without it the default project still reads.
  useEffect(() => {
    const controller = new AbortController();
    void fetchCoverageProjects(controller.signal)
      .then(setProjects)
      .catch(() => setProjects([]));
    return () => controller.abort();
  }, []);

  const selectMission = useCallback((next: number | null) => {
    const nextScope = nextCoverageScope(scopeRef.current, next);
    scopeRef.current = nextScope;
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
        if (cause instanceof DOMException && cause.name === "AbortError") return;
        if (!isCurrentCoverageScope(started, scopeRef.current)) return;
        setLoadError(cause instanceof Error ? cause.message : "Failed to load coverage");
      });
    loadTruthForScope(started, controller.signal);
    return () => controller.abort();
  }, [scope, loadTruthForScope]);

  const handleScan = useCallback(async () => {
    const started = scopeRef.current;
    setScanning(true);
    setActionError(null);
    setActionNotice(null);
    try {
      const next = await runWildFileScan(undefined, started.mission);
      if (!isCurrentCoverageScope(started, scopeRef.current)) return;
      setShown({ scope: started, data: next });
      // The refreshed counts and "Scanned just now" are the confirmation.
      setLoadError(null);
      loadTruthForScope(started);
    } catch (cause) {
      if (!isCurrentCoverageScope(started, scopeRef.current)) return;
      setActionError(cause instanceof Error ? cause.message : "Scan failed");
    } finally {
      if (isCurrentCoverageScope(started, scopeRef.current)) setScanning(false);
    }
  }, [loadTruthForScope]);

  const handleAssociate = useCallback(
    async (path: string, featureIds: string[]) => {
      const started = scopeRef.current;
      setActionError(null);
      setActionNotice(null);
      try {
        const next = await associateWildFile(path, featureIds, undefined, started.mission);
        if (!isCurrentCoverageScope(started, scopeRef.current)) return;
        setShown({ scope: started, data: next });
        setActionNotice(
          tr(locale, `已将 ${path} 关联到 ${featureIds.join(", ")}`, `Linked ${path} to ${featureIds.join(", ")}`),
        );
        loadTruthForScope(started);
      } catch (cause) {
        if (!isCurrentCoverageScope(started, scopeRef.current)) return;
        setActionError(cause instanceof Error ? cause.message : "Association failed");
      }
    },
    [loadTruthForScope, locale],
  );

  const wild = data?.report.counts.unassociated_wild ?? null;
  const truthOpen = truthData ? truthData.counts.enforced_violations + truthData.counts.warn : null;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-2 px-4 pt-3 pb-2 sm:px-5">
        <div className="flex items-center gap-1" role="tablist" aria-label={tr(locale, "覆盖视图", "Coverage view")}>
          <button
            type="button"
            role="tab"
            aria-selected={tab === "files"}
            onClick={() => setTab("files")}
            className={cx(chip(tab === "files"), FOCUS_RING)}
          >
            <FileSearch size={13} aria-hidden="true" />
            {tr(locale, "文件覆盖", "File coverage")}
            {wild !== null && wild > 0 && <span className="tnum text-warning">{wild}</span>}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === "dependencies"}
            onClick={() => setTab("dependencies")}
            className={cx(chip(tab === "dependencies"), FOCUS_RING)}
          >
            <GitBranch size={13} aria-hidden="true" />
            {tr(locale, "依赖真值校验", "Dependency checks")}
            {truthOpen !== null && truthOpen > 0 && <span className="tnum text-warning">{truthOpen}</span>}
          </button>
        </div>
        {projects.length > 0 ? (
          <select
            aria-label={tr(locale, "项目", "Project")}
            data-testid="coverage-project-select"
            value={mission === null ? "" : String(mission)}
            onChange={(event) => {
              const next = event.target.value;
              selectMission(next === "" ? null : Number(next));
            }}
            className={cx(
              "h-7 max-w-[14rem] min-w-0 truncate rounded-control bg-surface px-2 text-caption text-foreground shadow-hairline",
              FOCUS_RING,
            )}
          >
            <option value="">{tr(locale, "默认项目（本服务器）", "Default project (this server)")}</option>
            {projects.map((project) => (
              <option key={project.mission} value={String(project.mission)} title={project.registry}>
                {project.label}
              </option>
            ))}
          </select>
        ) : null}
        <div className="ml-auto flex items-center gap-2">
          {data && (
            <span className="tnum text-caption text-faint-foreground">
              {tr(locale, `扫描于 ${relativeTime(data.report.scanned_at_ms, locale)}`, `Scanned ${relativeTime(data.report.scanned_at_ms, locale)}`)}
            </span>
          )}
          {data && tab === "files" && (
            <button
              type="button"
              onClick={() => void handleScan()}
              disabled={scanning}
              className={cx(
                "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-foreground px-2.5 text-caption font-medium text-background transition-opacity hover:opacity-90 disabled:opacity-50",
                FOCUS_RING,
              )}
            >
              <RefreshCw size={12} aria-hidden="true" className={cx(scanning && "animate-spin")} />
              {scanning ? tr(locale, "扫描中…", "Scanning…") : tr(locale, "重新扫描", "Scan")}
            </button>
          )}
        </div>
      </div>

      {!data ? (
        <div className="grid flex-1 place-items-center px-6 text-label text-muted-foreground">
          {loadError
            ? tr(locale, `无法读取文件覆盖：${loadError}`, `File coverage could not be loaded: ${loadError}`)
            : tr(locale, "正在读取文件覆盖…", "Loading file coverage…")}
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto max-w-[1600px] px-4 pb-6 sm:px-5">
            {tab === "files" ? (
              /* A new scope remounts the panel: no selection from another project survives. */
              <WildFileScanPanel
                key={scope.epoch}
                data={data}
                actionError={actionError}
                actionNotice={actionNotice}
                onAssociate={handleAssociate}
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
