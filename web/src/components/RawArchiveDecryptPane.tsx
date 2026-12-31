import { Download, KeyRound } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  fetchRawSessionSegments,
  fetchSegmentCiphertext,
  formatArchiveSessionDisplay,
  formatBytes,
  formatSourceLabel,
  saveRememberedArchiveKey,
  type RawSessionSegment,
  type RawSessionSummary,
} from "../rawArchive";
import { openSrw1, parseArchiveKey, reassembleDecrypted, type ArchiveKey } from "../srw1";
import { RawTranscriptPane } from "./RawTranscriptPane";
import { BTN_PRIMARY, BTN_SUBTLE, CopyTextButton, FIELD_INPUT, FOCUS_RING, NoticeBanner, cx, tr, useLocale } from "./ui";

const KEYCHAIN_HINT = "security find-generic-password -s thinkseek.keep.master-key -w | pbcopy";
const MAX_INLINE_PREVIEW_BYTES = 2 * 1024 * 1024;
const FETCH_CONCURRENCY = 4;

async function fetchSegmentsDecrypted(
  segments: readonly RawSessionSegment[],
  useServerDecrypt: boolean,
  archiveKey: ArchiveKey | null,
  signal: AbortSignal,
  onProgress: (done: number, total: number) => void,
): Promise<Uint8Array> {
  const parts: { byteOffset: number; plain: Uint8Array; plainSha256: string }[] = new Array(segments.length);
  let cursor = 0;
  let completed = 0;
  const worker = async () => {
    while (cursor < segments.length) {
      const idx = cursor++;
      const seg = segments[idx]!;
      const plain = useServerDecrypt
        ? await fetchSegmentCiphertext(seg.plaintext_url, signal)
        : await openSrw1(archiveKey!, await fetchSegmentCiphertext(seg.ciphertext_url, signal));
      parts[idx] = { byteOffset: seg.byte_offset, plain, plainSha256: seg.plain_sha256 };
      completed++;
      onProgress(completed, segments.length);
    }
  };
  await Promise.all(Array.from({ length: Math.min(FETCH_CONCURRENCY, segments.length) }, () => worker()));
  return reassembleDecrypted(parts);
}

function previewSliceOf(segments: readonly RawSessionSegment[]): RawSessionSegment[] {
  const picked: RawSessionSegment[] = [];
  let bytes = 0;
  for (const seg of segments) {
    if (picked.length > 0 && bytes + seg.plain_bytes > MAX_INLINE_PREVIEW_BYTES) break;
    picked.push(seg);
    bytes += seg.plain_bytes;
  }
  return picked;
}

export function RawArchiveDecryptPane(p: {
  session: RawSessionSummary;
  archiveKey: ArchiveKey | null;
  serverDecryptKeyIds: readonly string[];
  expectedKeyIds: readonly string[];
  onUnlocked: (key: ArchiveKey) => void;
}) {
  const { session, archiveKey, serverDecryptKeyIds, expectedKeyIds, onUnlocked } = p;
  const { locale, t } = useLocale();
  const [keyInput, setKeyInput] = useState("");
  const [rememberKey, setRememberKey] = useState(false);
  const [keyError, setKeyError] = useState<string | null>(null);
  const [allSegments, setAllSegments] = useState<RawSessionSegment[]>([]);
  const [loadedSegCount, setLoadedSegCount] = useState(0);
  const [plainBytes, setPlainBytes] = useState<Uint8Array | null>(null);
  const [statusNote, setStatusNote] = useState<string | null>(null);
  const [decryptError, setDecryptError] = useState<string | null>(null);
  const [downloadingFull, setDownloadingFull] = useState(false);
  const fullAcRef = useRef<AbortController | null>(null);

  const { node_name: nodeName, session_key: sessionKey, generation, recipient_key_id: recipientKeyId, logical_path: logicalPath } = session;
  const streamKey = `${nodeName}|${sessionKey}|${generation}`;
  const useServerDecrypt = serverDecryptKeyIds.includes(recipientKeyId);
  const keyMatches = useServerDecrypt || Boolean(archiveKey && archiveKey.keyId === recipientKeyId);

  useEffect(() => {
    fullAcRef.current?.abort();
    fullAcRef.current = null;
    setAllSegments([]);
    setLoadedSegCount(0);
    setPlainBytes(null);
    setDecryptError(null);
    setDownloadingFull(false);
    if (!keyMatches) { setStatusNote(null); return; }
    const ac = new AbortController();
    void (async () => {
      try {
        setStatusNote(tr(locale, "读取归档分片清单…", "Loading archive segment manifest…"));
        const { segments } = await fetchRawSessionSegments(nodeName, sessionKey, generation, ac.signal);
        if (ac.signal.aborted) return;
        setAllSegments(segments);
        if (segments.length === 0) { setPlainBytes(new Uint8Array()); setStatusNote(null); return; }
        const initial = previewSliceOf(segments);
        setStatusNote(tr(locale, `加载分片 0/${initial.length}…`, `Loading segment 0/${initial.length}…`));
        const merged = await fetchSegmentsDecrypted(initial, useServerDecrypt, archiveKey, ac.signal, (done, total) => {
          if (!ac.signal.aborted) setStatusNote(tr(locale, `加载分片 ${done}/${total}…`, `Loading segment ${done}/${total}…`));
        });
        if (!ac.signal.aborted) {
          setLoadedSegCount(initial.length);
          setPlainBytes(merged);
          setStatusNote(null);
        }
      } catch (err: unknown) {
        if (!ac.signal.aborted) { setStatusNote(null); setDecryptError(err instanceof Error ? err.message : String(err)); }
      }
    })();
    return () => { ac.abort(); fullAcRef.current?.abort(); };
  }, [nodeName, sessionKey, generation, recipientKeyId, archiveKey, keyMatches, useServerDecrypt, locale]);

  const loadAllSegments = useCallback(async (triggerDownload: boolean) => {
    if (allSegments.length === 0) return;
    fullAcRef.current?.abort();
    const ac = new AbortController();
    fullAcRef.current = ac;
    setDecryptError(null);
    setDownloadingFull(triggerDownload);
    try {
      setStatusNote(tr(locale, `正在加载全部 ${allSegments.length} 个分片…`, `Loading all ${allSegments.length} segments…`));
      const merged = await fetchSegmentsDecrypted(allSegments, useServerDecrypt, archiveKey, ac.signal, (done, total) => {
        if (!ac.signal.aborted) setStatusNote(tr(locale, `加载完整会话 ${done}/${total}…`, `Loading full session ${done}/${total}…`));
      });
      if (ac.signal.aborted) return;
      setLoadedSegCount(allSegments.length);
      setPlainBytes(merged);
      setStatusNote(null);
      if (triggerDownload) {
        const copy = new Uint8Array(merged.byteLength);
        copy.set(merged);
        const url = URL.createObjectURL(new Blob([copy], { type: "application/x-ndjson;charset=utf-8" }));
        const a = document.createElement("a");
        a.href = url;
        a.download = logicalPath.split("/").pop() || `${sessionKey}.jsonl`;
        a.click();
        URL.revokeObjectURL(url);
      }
    } catch (err: unknown) {
      if (!ac.signal.aborted) { setStatusNote(null); setDecryptError(err instanceof Error ? err.message : String(err)); }
    } finally {
      if (!ac.signal.aborted) setDownloadingFull(false);
    }
  }, [allSegments, archiveKey, locale, logicalPath, sessionKey, useServerDecrypt]);

  const handleUnlock = useCallback(async () => {
    setKeyError(null);
    try {
      const parsed = await parseArchiveKey(keyInput);
      const want = expectedKeyIds.length > 0 ? expectedKeyIds : [recipientKeyId];
      if (!want.includes(parsed.keyId)) {
        setKeyError(t(`密钥指纹不匹配：当前 ${parsed.keyId}，归档需要 ${want.join(", ")}`, `Key mismatch: got ${parsed.keyId}, want ${want.join(", ")}`));
        return;
      }
      saveRememberedArchiveKey(rememberKey ? keyInput.trim() : null);
      setKeyInput("");
      onUnlocked(parsed);
    } catch (err: unknown) {
      setKeyError(err instanceof Error ? err.message : String(err));
    }
  }, [expectedKeyIds, keyInput, onUnlocked, recipientKeyId, rememberKey, t]);

  const handleDownload = useCallback(() => {
    if (allSegments.length > loadedSegCount) { void loadAllSegments(true); return; }
    if (!plainBytes) return;
    const copy = new Uint8Array(plainBytes.byteLength);
    copy.set(plainBytes);
    const url = URL.createObjectURL(new Blob([copy], { type: "application/x-ndjson;charset=utf-8" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = logicalPath.split("/").pop() || `${sessionKey}.jsonl`;
    a.click();
    URL.revokeObjectURL(url);
  }, [allSegments.length, loadAllSegments, loadedSegCount, logicalPath, plainBytes, sessionKey]);

  const previewText = useMemo(() => {
    if (!plainBytes) return "";
    const slice = plainBytes.byteLength > MAX_INLINE_PREVIEW_BYTES ? plainBytes.subarray(0, MAX_INLINE_PREVIEW_BYTES) : plainBytes;
    return new TextDecoder("utf-8", { fatal: false }).decode(slice);
  }, [plainBytes]);

  if (!keyMatches) {
    return (
      <div className="flex flex-1 items-center justify-center overflow-y-auto p-6">
        <div className="w-full max-w-md space-y-4 rounded-card border border-surface-border bg-surface p-5 shadow-surface">
          <div className="flex items-center gap-2 text-title-sm font-semibold text-foreground">
            <KeyRound size={16} />
            <span>{t("浏览器本地解密（零明文上云）", "Local Browser Decryption (Zero-Knowledge)")}</span>
          </div>
          <p className="text-caption text-muted-foreground">
            {t("粘贴现有 Keep 主密钥（thinkseek.keep.master-key）或 srw1sec_ 私钥。派生与解密完全在当前浏览器本地执行，绝不上传服务器。", "Paste your existing Keep master-key or srw1sec_ key. Derivation and SRW1 decryption run strictly locally in this browser.")}
          </p>
          <div className="flex items-center gap-1.5 rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 font-mono text-micro text-muted-foreground">
            <span className="min-w-0 flex-1 truncate" title={KEYCHAIN_HINT}>{KEYCHAIN_HINT}</span>
            <CopyTextButton locale={locale} text={KEYCHAIN_HINT} label={t("复制取密钥命令", "Copy keychain command")} />
          </div>
          <input
            type="password"
            autoComplete="off"
            value={keyInput}
            onChange={(e) => setKeyInput(e.target.value)}
            onKeyDown={(e) => { if (e.key === "Enter" && keyInput.trim()) void handleUnlock(); }}
            aria-label={t("主密钥或 srw1sec_ 私钥", "Master key or srw1sec_ private key")}
            placeholder={t("粘贴主密钥或 srw1sec_…", "Paste master-key or srw1sec_…")}
            className={cx(FIELD_INPUT, "h-9 w-full font-mono text-caption pointer-coarse:h-11")}
          />
          <label className="flex items-center gap-2 text-caption text-muted-foreground">
            <input type="checkbox" checked={rememberKey} onChange={(e) => setRememberKey(e.target.checked)} />
            <span>{t("仅记住在当前浏览器本地（随时可锁定清除）", "Remember locally in this browser only")}</span>
          </label>
          {keyError && <NoticeBanner tone="fail">{keyError}</NoticeBanner>}
          <button type="button" disabled={!keyInput.trim()} onClick={() => void handleUnlock()} className={cx(BTN_PRIMARY, "h-9 w-full justify-center pointer-coarse:h-11", FOCUS_RING)}>
            {t("本地验证并解锁", "Verify & Unlock Locally")}
          </button>
        </div>
      </div>
    );
  }

  const hasMoreSegments = allSegments.length > loadedSegCount;
  const display = formatArchiveSessionDisplay(session);
  const sourceLabel = formatSourceLabel(session.source_kind, locale);
  return (
    <>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-4 py-2.5">
        <div className="min-w-0 flex-1">
          <div className="flex items-baseline gap-2">
            <span className="truncate text-label font-semibold text-foreground" title={logicalPath}>
              {display.title}
            </span>
            {display.subtitle && (
              <span className="shrink-0 font-mono text-micro text-muted-foreground">
                {display.subtitle}
              </span>
            )}
          </div>
          <div className="truncate text-micro text-muted-foreground tnum" title={logicalPath}>
            {nodeName} · {sourceLabel} · {formatBytes(session.plain_bytes)}
            {session.segment_count > 1 ? ` · ${t(`${session.segment_count} 分片`, `${session.segment_count} segs`)}` : ""}
          </div>
        </div>
        {(plainBytes || allSegments.length > 0) && (
          <button
            type="button"
            disabled={downloadingFull}
            onClick={handleDownload}
            className={cx(BTN_SUBTLE, "h-8 shrink-0 gap-1.5 pointer-coarse:h-10", FOCUS_RING)}
          >
            <Download size={13} aria-hidden="true" />
            <span>{downloadingFull ? t("打包下载中…", "Downloading…") : t("下载原文", "Download")}</span>
          </button>
        )}
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4">
        <div className="mx-auto w-full max-w-3xl">
        {statusNote && <p role="status" className="mb-2 text-caption text-muted-foreground">{statusNote}</p>}
        {decryptError && <NoticeBanner tone="fail">{decryptError}</NoticeBanner>}
        {plainBytes && (
          <>
            {(hasMoreSegments || plainBytes.byteLength > MAX_INLINE_PREVIEW_BYTES) && (
              <div className="mb-3 flex flex-wrap items-center gap-2">
                <NoticeBanner tone="info">
                  {hasMoreSegments
                    ? t(`已快速加载前 ${loadedSegCount}/${allSegments.length} 分片（${formatBytes(plainBytes.byteLength)} / ${formatBytes(session.plain_bytes)}），点击「下载原文」可获取 100% 完整文件。`, `Loaded first ${loadedSegCount}/${allSegments.length} segments (${formatBytes(plainBytes.byteLength)} / ${formatBytes(session.plain_bytes)}); use Download for the full verbatim file.`)
                    : t("文件超过 2 MiB，当前展示前 2 MiB，点击右上角「下载原文」获取完整文件。", "Showing first 2 MiB inline; use Download for the full verbatim file.")}
                </NoticeBanner>
              </div>
            )}
            <RawTranscriptPane key={streamKey} text={previewText} truncated={hasMoreSegments || plainBytes.byteLength > MAX_INLINE_PREVIEW_BYTES} />
          </>
        )}
        </div>
      </div>
    </>
  );
}
