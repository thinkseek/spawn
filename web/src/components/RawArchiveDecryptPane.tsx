import { Download, KeyRound } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import { fetchRawSessionSegments, fetchSegmentCiphertext, formatBytes, saveRememberedArchiveKey, type RawSessionSummary } from "../rawArchive";
import { openSrw1, parseArchiveKey, reassembleDecrypted, type ArchiveKey } from "../srw1";
import { RawTranscriptPane } from "./RawTranscriptPane";
import { BTN_PRIMARY, BTN_SUBTLE, CopyTextButton, FIELD_INPUT, FOCUS_RING, NoticeBanner, cx, useLocale } from "./ui";

const KEYCHAIN_HINT = "security find-generic-password -s thinkseek.keep.master-key -w | pbcopy";
const MAX_INLINE_PREVIEW_BYTES = 2 * 1024 * 1024;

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
  const [plainBytes, setPlainBytes] = useState<Uint8Array | null>(null);
  const [statusNote, setStatusNote] = useState<string | null>(null);
  const [decryptError, setDecryptError] = useState<string | null>(null);
  const useServerDecrypt = serverDecryptKeyIds.includes(session.recipient_key_id);
  const keyMatches = useServerDecrypt || Boolean(archiveKey && archiveKey.keyId === session.recipient_key_id);

  useEffect(() => {
    setPlainBytes(null);
    setDecryptError(null);
    if (!keyMatches) { setStatusNote(null); return; }
    const ac = new AbortController();
    void (async () => {
      try {
        setStatusNote(t("读取归档分片清单…", "Loading archive segment manifest…"));
        const { segments } = await fetchRawSessionSegments(session.node_name, session.session_key, session.generation, ac.signal);
        const parts: { byteOffset: number; plain: Uint8Array; plainSha256: string }[] = [];
        for (let i = 0; i < segments.length; i++) {
          const seg = segments[i]!;
          setStatusNote(t(`加载分片 ${i + 1}/${segments.length}…`, `Loading segment ${i + 1}/${segments.length}…`));
          const plain = useServerDecrypt
            ? await fetchSegmentCiphertext(seg.plaintext_url, ac.signal)
            : await openSrw1(archiveKey!, await fetchSegmentCiphertext(seg.ciphertext_url, ac.signal));
          parts.push({ byteOffset: seg.byte_offset, plain, plainSha256: seg.plain_sha256 });
        }
        const merged = await reassembleDecrypted(parts);
        if (!ac.signal.aborted) { setPlainBytes(merged); setStatusNote(null); }
      } catch (err: unknown) {
        if (!ac.signal.aborted) { setStatusNote(null); setDecryptError(err instanceof Error ? err.message : String(err)); }
      }
    })();
    return () => ac.abort();
  }, [session, archiveKey, keyMatches, useServerDecrypt, t]);

  const handleUnlock = useCallback(async () => {
    setKeyError(null);
    try {
      const parsed = await parseArchiveKey(keyInput);
      const want = expectedKeyIds.length > 0 ? expectedKeyIds : [session.recipient_key_id];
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
  }, [expectedKeyIds, keyInput, onUnlocked, rememberKey, session.recipient_key_id, t]);

  const handleDownload = useCallback(() => {
    if (!plainBytes) return;
    const copy = new Uint8Array(plainBytes.byteLength);
    copy.set(plainBytes);
    const url = URL.createObjectURL(new Blob([copy], { type: "application/x-ndjson;charset=utf-8" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = session.logical_path.split("/").pop() || `${session.session_key}.jsonl`;
    a.click();
    URL.revokeObjectURL(url);
  }, [plainBytes, session.logical_path, session.session_key]);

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
            placeholder={t("粘贴主密钥或 srw1sec_…", "Paste master-key or srw1sec_…")}
            className={cx(FIELD_INPUT, "h-9 w-full font-mono text-caption")}
          />
          <label className="flex items-center gap-2 text-caption text-muted-foreground">
            <input type="checkbox" checked={rememberKey} onChange={(e) => setRememberKey(e.target.checked)} />
            <span>{t("仅记住在当前浏览器本地（随时可锁定清除）", "Remember locally in this browser only")}</span>
          </label>
          {keyError && <NoticeBanner tone="fail">{keyError}</NoticeBanner>}
          <button type="button" disabled={!keyInput.trim()} onClick={() => void handleUnlock()} className={cx(BTN_PRIMARY, "h-9 w-full justify-center", FOCUS_RING)}>
            {t("本地验证并解锁", "Verify & Unlock Locally")}
          </button>
        </div>
      </div>
    );
  }

  return (
    <>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-4 py-2">
        <div className="min-w-0 flex-1">
          <div className="truncate font-mono text-caption font-medium text-foreground" title={session.logical_path}>{session.logical_path}</div>
          <div className="text-micro text-muted-foreground tnum">{session.node_name} · {session.source_kind} · {session.engine} · {formatBytes(session.plain_bytes)}</div>
        </div>
        {plainBytes && (
          <button type="button" onClick={handleDownload} className={cx(BTN_SUBTLE, "h-8 gap-1.5", FOCUS_RING)}>
            <Download size={13} />
            <span>{t("下载原文", "Download")}</span>
          </button>
        )}
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto p-4">
        {statusNote && <p className="text-caption text-muted-foreground">{statusNote}</p>}
        {decryptError && <NoticeBanner tone="fail">{decryptError}</NoticeBanner>}
        {plainBytes && (
          <>
            {plainBytes.byteLength > MAX_INLINE_PREVIEW_BYTES && (
              <div className="mb-3"><NoticeBanner tone="info">{t("文件超过 2 MiB，当前展示前 2 MiB，点击右上角「下载原文」获取完整文件。", "Showing first 2 MiB inline; use Download for the full verbatim file.")}</NoticeBanner></div>
            )}
            <RawTranscriptPane text={previewText} truncated={plainBytes.byteLength > MAX_INLINE_PREVIEW_BYTES} />
          </>
        )}
      </div>
    </>
  );
}
