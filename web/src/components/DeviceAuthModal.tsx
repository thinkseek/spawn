import {
  Check,
  KeyRound,
  Laptop,
  Link2,
  LogOut,
  Pencil,
  Plus,
  RefreshCw,
  ShieldCheck,
  ShieldOff,
  Trash2,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  bindCurrentDeviceCookie,
  fetchBoundDevices,
  getAuthCredentialSyncEpoch,
  getAuthEpoch,
  getAuthSyncEpoch,
  getServeToken,
  mintPairingDevice,
  renameBoundDevice,
  revokeBoundDevice,
  setServeToken,
  subscribeAuthEpoch,
  subscribeAuthSync,
  type AuthSessionInfo,
  type BindDeviceResponse,
  type DeviceRole,
  type DeviceTokenRecord,
} from "../api";
import {
  buildDevicePairingUrl,
  shouldClearBearerAfterAutoBind,
  suggestDefaultDeviceLabel,
  type SignOutResult,
} from "../deviceAuth";
import { useAuthReset, useMountedRef } from "../hooks/useCommon";
import {
  Ago,
  BTN_DANGER,
  BTN_ICON,
  BTN_PRIMARY,
  BTN_SUBTLE,
  CAPS_LABEL,
  Card,
  CloseBtn,
  CopyTextButton,
  Drawer,
  FIELD_INPUT,
  FOCUS_RING,
  NoticeBanner,
  cx,
  tr,
  useLocale,
} from "./ui";
import { Badge } from "./ui/badge";

export interface DeviceAuthModalProps {
  session: AuthSessionInfo | null;
  hasStoredToken: boolean;
  appSigningOut?: boolean;
  readOnly?: boolean;
  onClose: () => void;
  onSessionChanged: () => void;
  onSignOut: (options?: { revokeCurrent?: boolean }) => Promise<SignOutResult>;
}

const DEVICE_LISTS = new Map<boolean, DeviceTokenRecord[]>();
let deviceListScope: string | null = null;

const sessionCacheKey = (session: AuthSessionInfo | null): string =>
  `${session?.principal ?? ""}:${session?.device?.id ?? ""}:${session?.role ?? ""}:${session?.can_mutate ?? ""}`;
const scopeForSession = (session: AuthSessionInfo | null): string => `${getAuthEpoch()}:${sessionCacheKey(session)}`;

const clearDeviceListCache = (): void => { DEVICE_LISTS.clear(); deviceListScope = null; };
subscribeAuthEpoch(clearDeviceListCache);
subscribeAuthSync(clearDeviceListCache);

function cachedDevices(session: AuthSessionInfo | null, includeRevoked: boolean): DeviceTokenRecord[] | null {
  return deviceListScope === scopeForSession(session) ? (DEVICE_LISTS.get(includeRevoked) ?? null) : null;
}

function rememberDevices(session: AuthSessionInfo | null, includeRevoked: boolean, devices: DeviceTokenRecord[]): void {
  const scope = scopeForSession(session);
  if (deviceListScope !== scope) { DEVICE_LISTS.clear(); deviceListScope = scope; }
  DEVICE_LISTS.set(includeRevoked, devices);
}

export async function warmDevices(session: AuthSessionInfo | null = null): Promise<void> {
  const epoch = getAuthEpoch(), scope = scopeForSession(session);
  const res = await fetchBoundDevices(false).catch(() => null);
  if (!res?.ok || getAuthEpoch() !== epoch || scopeForSession(session) !== scope) return;
  rememberDevices(session, false, res.data);
}

const roleWord = (role: DeviceRole, locale: "zh" | "en"): string =>
  role === "operator" ? tr(locale, "可操控", "Can operate") : tr(locale, "仅查看", "View only");

export function DeviceAuthModal(p: DeviceAuthModalProps) {
  const { session, hasStoredToken, appSigningOut = false, readOnly = false, onClose, onSessionChanged, onSignOut } = p;
  const { locale, t } = useLocale();
  const canMutate = Boolean(session?.can_mutate) && !readOnly;

  const [devices, setDevices] = useState<DeviceTokenRecord[]>(() => cachedDevices(session, false) ?? []);
  const [includeRevoked, setIncludeRevoked] = useState(false);
  const [loadingDevices, setLoadingDevices] = useState(false);
  const [listError, setListError] = useState<string | null>(null);
  const [bindLabel, setBindLabel] = useState("");
  const [bindingBrowser, setBindingBrowser] = useState(false);
  const [bindFeedback, setBindFeedback] = useState<string | null>(null);
  const [pairLabel, setPairLabel] = useState("");
  const [pairRole, setPairRole] = useState<DeviceRole>("operator");
  const [mintingPair, setMintingPair] = useState(false);
  const [mintError, setMintError] = useState<string | null>(null);
  const [minted, setMinted] = useState<BindDeviceResponse | null>(null);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editLabel, setEditLabel] = useState("");
  const [savingRenameId, setSavingRenameId] = useState<string | null>(null);
  const [confirmRevokeId, setConfirmRevokeId] = useState<string | null>(null);
  const [revokingId, setRevokingId] = useState<string | null>(null);
  const [signingOut, setSigningOut] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  const signOutBusy = signingOut || appSigningOut;
  const mountedRef = useMountedRef();
  const loadAbortRef = useRef<AbortController | null>(null);
  const loadSeqRef = useRef(0);
  const bindAbortRef = useRef<AbortController | null>(null);
  const mintAbortRef = useRef<AbortController | null>(null);
  const renameAbortRef = useRef<AbortController | null>(null);
  const sessionKey = sessionCacheKey(session);
  const lastSessionKeyRef = useRef(sessionKey);
  const defaultLabel = useMemo(
    () => suggestDefaultDeviceLabel(typeof navigator !== "undefined" ? navigator.userAgent : null),
    [],
  );

  const authSame = (ep: number, sync: number) => getAuthEpoch() === ep && getAuthSyncEpoch() === sync;

  useAuthReset(() => {
    loadAbortRef.current?.abort();
    loadAbortRef.current = null;
    loadSeqRef.current += 1;
    mintAbortRef.current?.abort();
    mintAbortRef.current = null;
    renameAbortRef.current?.abort();
    renameAbortRef.current = null;
    clearDeviceListCache();
    setDevices([]);
    setLoadingDevices(false);
    setMintingPair(false);
    setMinted(null);
    setMintError(null);
    setListError(null);
  });

  useEffect(
    () => () => {
      loadAbortRef.current?.abort();
      loadAbortRef.current = null;
      loadSeqRef.current += 1;
      bindAbortRef.current?.abort();
      bindAbortRef.current = null;
      mintAbortRef.current?.abort();
      mintAbortRef.current = null;
      renameAbortRef.current?.abort();
      renameAbortRef.current = null;
    },
    [],
  );

  useEffect(() => {
    if (lastSessionKeyRef.current === sessionKey) return;
    lastSessionKeyRef.current = sessionKey;
    loadAbortRef.current?.abort();
    loadAbortRef.current = null;
    loadSeqRef.current += 1;
    bindAbortRef.current?.abort();
    bindAbortRef.current = null;
    mintAbortRef.current?.abort();
    mintAbortRef.current = null;
    renameAbortRef.current?.abort();
    renameAbortRef.current = null;
    clearDeviceListCache();
    setDevices([]);
    setMinted(null);
    setMintError(null);
    setActionError(null);
  }, [sessionKey]);

  const loadDevices = useCallback(async () => {
    if (!canMutate) return;
    loadAbortRef.current?.abort();
    const controller = new AbortController();
    loadAbortRef.current = controller;
    const seq = ++loadSeqRef.current;
    const epoch = getAuthEpoch();
    const sync = getAuthSyncEpoch();
    const requestSession = session;
    const isCurrent = () =>
      mountedRef.current &&
      !controller.signal.aborted &&
      seq === loadSeqRef.current &&
      authSame(epoch, sync);
    setLoadingDevices(true);
    setListError(null);
    try {
      const res = await fetchBoundDevices(includeRevoked, controller.signal);
      if (!isCurrent()) return;
      if (!res.ok) {
        setListError(
          res.status === 503
            ? t("服务端未启用设备存储，暂时无法管理设备。", "Device storage is not enabled on the server.")
            : res.message,
        );
        return;
      }
      rememberDevices(requestSession, includeRevoked, res.data);
      setDevices(res.data);
    } catch (cause) {
      if (!isCurrent()) return;
      setListError(
        cause instanceof Error
          ? cause.message
          : t("设备列表加载失败，请稍后重试。", "Could not load devices; try again."),
      );
    } finally {
      if (loadAbortRef.current === controller) loadAbortRef.current = null;
      if (mountedRef.current && seq === loadSeqRef.current) setLoadingDevices(false);
    }
  }, [canMutate, includeRevoked, mountedRef, session, t]);

  useEffect(() => {
    void loadDevices();
    return () => {
      loadAbortRef.current?.abort();
      loadAbortRef.current = null;
    };
  }, [loadDevices]);

  const handleBindCurrentBrowser = async () => {
    if (bindingBrowser || !canMutate) return;
    bindAbortRef.current?.abort();
    const controller = new AbortController();
    bindAbortRef.current = controller;
    const isCurrent = () => mountedRef.current && !controller.signal.aborted;
    setBindingBrowser(true);
    setBindFeedback(null);
    setActionError(null);
    const bearerBefore = getServeToken();
    const epochBefore = getAuthEpoch();
    const syncBefore = getAuthSyncEpoch();
    try {
      const bind = await bindCurrentDeviceCookie(
        {
          label: bindLabel.trim() || defaultLabel,
          role: "operator",
          mint_new: false,
        },
        controller.signal,
      );
      if (!isCurrent() || bind.kind === "stale") return;
      if (bind.kind === "refused") {
        setActionError(bind.message);
        return;
      }
      if (bind.kind === "cookie_not_kept") {
        setActionError(
          bind.left_active === null
            ? t(
                "浏览器没有保存登录状态（可能禁用了 Cookie），将继续使用当前令牌登录。",
                "This browser didn't keep the sign-in (cookies may be blocked); it stays signed in with its current token.",
              )
            : t(
                `浏览器没有保存登录状态，将继续使用当前令牌登录。为它新建的设备「${bind.device.label}」未能自动移除（${bind.left_active.message}），请在下方列表中吊销。`,
                `This browser didn't keep the sign-in; it stays signed in with its current token. ` +
                  `The device "${bind.device.label}" made for it could not be removed ` +
                  `(${bind.left_active.message}); revoke it in the list below.`,
              ),
        );
        void loadDevices();
        return;
      }
      const stillCurrent =
        bearerBefore !== null
          ? shouldClearBearerAfterAutoBind(
              bind,
              bearerBefore,
              getServeToken(),
              epochBefore,
              getAuthEpoch(),
              syncBefore,
              getAuthSyncEpoch(),
            )
          : getServeToken() === null &&
            getAuthEpoch() === epochBefore + 1 &&
            getAuthSyncEpoch() === syncBefore;
      if (!stillCurrent) return;
      if (bearerBefore !== null) setServeToken(null, { keepLive: true, advanceEpoch: false });
      setBindLabel("");
      setBindFeedback(
        t("已记住当前设备，下次无需输入令牌。", "This device is remembered; no token needed next time."),
      );
      onSessionChanged();
      void loadDevices();
    } catch (cause) {
      if (isCurrent() && authSame(epochBefore, syncBefore)) {
        setActionError(
          cause instanceof Error
            ? cause.message
            : t("绑定当前设备失败，请稍后重试。", "Could not remember this device; try again."),
        );
      }
    } finally {
      if (bindAbortRef.current === controller) bindAbortRef.current = null;
      if (mountedRef.current) setBindingBrowser(false);
    }
  };

  const handleMintPairing = async () => {
    if (mintingPair || !canMutate) return;
    mintAbortRef.current?.abort();
    const controller = new AbortController();
    mintAbortRef.current = controller;
    const epochBefore = getAuthEpoch();
    const syncBefore = getAuthSyncEpoch();
    const isCurrent = () =>
      mountedRef.current && !controller.signal.aborted && authSame(epochBefore, syncBefore);
    setMintingPair(true);
    setMintError(null);
    setActionError(null);
    try {
      const res = await mintPairingDevice(
        {
          label: pairLabel.trim() || t("移动设备", "Mobile device"),
          role: pairRole,
        },
        controller.signal,
      );
      if (!isCurrent()) return;
      if (!res.ok) {
        setMintError(res.message);
        return;
      }
      setMinted(res.data);
      setPairLabel("");
      void loadDevices();
    } catch (cause) {
      if (!isCurrent()) return;
      setMintError(
        cause instanceof Error
          ? cause.message
          : t("生成配对链接失败，请稍后重试。", "Could not create the pairing link; try again."),
      );
    } finally {
      if (mintAbortRef.current === controller) {
        mintAbortRef.current = null;
        if (mountedRef.current) setMintingPair(false);
      }
    }
  };

  const handleSaveRename = async (deviceId: string) => {
    const trimmed = editLabel.trim();
    if (!trimmed || savingRenameId || !canMutate) return;
    renameAbortRef.current?.abort();
    const controller = new AbortController();
    renameAbortRef.current = controller;
    const epochBefore = getAuthEpoch();
    const syncBefore = getAuthSyncEpoch();
    const isCurrent = () =>
      mountedRef.current && !controller.signal.aborted && authSame(epochBefore, syncBefore);
    setSavingRenameId(deviceId);
    setActionError(null);
    try {
      const res = await renameBoundDevice(deviceId, trimmed, controller.signal);
      if (!isCurrent()) return;
      if (!res.ok) {
        setActionError(res.message);
        return;
      }
      setEditingId(null);
      setDevices((prev) =>
        prev.map((d) => (d.id === deviceId ? { ...res.data, is_current: d.is_current } : d)),
      );
      if (session?.device?.id === deviceId) onSessionChanged();
    } catch (cause) {
      if (!isCurrent()) return;
      setActionError(
        cause instanceof Error
          ? cause.message
          : t("重命名设备失败，请稍后重试。", "Could not rename device; try again."),
      );
    } finally {
      if (renameAbortRef.current === controller) renameAbortRef.current = null;
      if (mountedRef.current) setSavingRenameId(null);
    }
  };

  const handleRevoke = async (device: DeviceTokenRecord) => {
    if (revokingId || signOutBusy || !canMutate) return;
    setRevokingId(device.id);
    setActionError(null);
    const tokenBefore = getServeToken();
    const epochBefore = getAuthEpoch();
    const syncBefore = getAuthSyncEpoch();
    const credSyncBefore = getAuthCredentialSyncEpoch();
    const isCurrentDevice = Boolean(device.is_current || session?.device?.id === device.id);
    try {
      const res = await revokeBoundDevice(device.id);
      if (!res.ok) {
        if (mountedRef.current && authSame(epochBefore, syncBefore)) setActionError(res.message);
        return;
      }
      if (isCurrentDevice) {
        if (
          getServeToken() !== tokenBefore ||
          getAuthEpoch() !== epochBefore ||
          getAuthCredentialSyncEpoch() !== credSyncBefore
        ) {
          return;
        }
        await onSignOut({ revokeCurrent: false });
        return;
      }
      if (mountedRef.current) await loadDevices();
    } finally {
      if (mountedRef.current) {
        setRevokingId(null);
        setConfirmRevokeId(null);
      }
    }
  };

  const handleSignOutCurrent = async (revokeCurrent: boolean) => {
    if (signOutBusy || revokingId !== null) return;
    setSigningOut(true);
    setActionError(null);
    try {
      const res = await onSignOut({ revokeCurrent });
      if (res.kind === "revoke_failed" && !res.signedOut && mountedRef.current)
        setActionError(res.message);
    } finally {
      if (mountedRef.current) setSigningOut(false);
    }
  };

  const pairingUrl = useMemo(() => {
    if (!minted?.token || typeof window === "undefined") return null;
    try {
      return buildDevicePairingUrl(window.location.href, minted.token);
    } catch {
      return null;
    }
  }, [minted]);

  const transportLabel = session?.cookie_bound
    ? t("已记住此设备", "Remembered device")
    : session?.principal === "local_owner"
      ? t("本机访问", "Local access")
      : session?.principal === "readonly_viewer"
        ? t("临时查看", "Temporary view")
        : t("访问令牌", "Access token");

  const copyRow = (value: string, label: string, primary: boolean) => (
    <div
      className={cx(
        "flex items-center gap-2 rounded-control bg-surface px-2.5 shadow-inset-field",
        primary ? "py-2" : "py-1.5",
      )}
    >
      <code
        className={cx(
          "min-w-0 flex-1 truncate font-mono",
          primary ? "text-caption text-foreground" : "text-micro text-muted-foreground",
        )}
      >
        {value}
      </code>
      <CopyTextButton locale={locale} text={value} label={label} />
    </div>
  );

  return (
    <Drawer
      onClose={onClose}
      width="max-w-2xl"
      header={
        <div className="flex min-w-0 items-center gap-2.5">
          <span className="grid size-7 shrink-0 place-items-center rounded-control bg-inset text-foreground shadow-hairline">
            <KeyRound size={15} />
          </span>
          <h2 className="min-w-0 truncate text-body font-semibold text-foreground">
            {t("设备与访问", "Devices & access")}
          </h2>
        </div>
      }
    >
      <div className="min-h-0 flex-1 space-y-5 overflow-y-auto overscroll-contain p-4 sm:p-5">
        {actionError && <NoticeBanner tone="fail">{actionError}</NoticeBanner>}
        {bindFeedback && (
          <p
            role="status"
            className="rounded-control bg-inset px-3 py-2 text-caption text-foreground shadow-hairline"
          >
            {bindFeedback}
          </p>
        )}

        <Card className="p-4">
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div>
              <div className={CAPS_LABEL}>{t("当前浏览器", "This browser")}</div>
              <div className="mt-1.5 flex flex-wrap items-center gap-2">
                <Badge tone={canMutate ? "success" : "info"} size="md">
                  {roleWord(canMutate ? "operator" : "viewer", locale)}
                </Badge>
                <Badge tone="neutral" size="md">
                  {transportLabel}
                </Badge>
              </div>
            </div>
            {(session?.cookie_bound || hasStoredToken) && (
              <div className="flex flex-wrap items-center gap-2">
                {session?.device && (
                  <button
                    type="button"
                    disabled={signOutBusy || revokingId !== null}
                    onClick={() => void handleSignOutCurrent(true)}
                    className={cx(BTN_DANGER, "h-8 gap-1.5 pointer-coarse:h-10", FOCUS_RING)}
                  >
                    <ShieldOff size={13} />
                    {t("退出并吊销本设备", "Sign out & revoke")}
                  </button>
                )}
                <button
                  type="button"
                  disabled={signOutBusy || revokingId !== null}
                  onClick={() => void handleSignOutCurrent(false)}
                  className={cx(BTN_SUBTLE, "h-8 gap-1.5 bg-inset disabled:opacity-50 pointer-coarse:h-10", FOCUS_RING)}
                >
                  <LogOut size={13} />
                  {t("退出登录", "Sign out")}
                </button>
              </div>
            )}
          </div>

          {session?.device && (
            <div className="mt-3 flex flex-wrap items-center gap-2 rounded-control bg-inset px-3 py-2 text-caption text-muted-foreground shadow-hairline">
              <Laptop size={14} className="shrink-0 text-foreground" />
              <span className="font-medium text-foreground">{session.device.label}</span>
              <span className="font-mono text-micro text-faint-foreground">({session.device.id})</span>
            </div>
          )}

          {canMutate && session && !session.cookie_bound && session.principal !== "local_owner" && (
            <div className="mt-3 rounded-control bg-inset p-3 shadow-hairline">
              <p className="text-caption text-muted-foreground">
                {t("绑定当前设备，以后免密访问。", "Remember this device so it signs in without a token.")}
              </p>
              <div className="mt-2.5 flex flex-wrap items-center gap-2">
                <input
                  type="text"
                  value={bindLabel}
                  maxLength={80}
                  onChange={(e) => setBindLabel(e.target.value)}
                  placeholder={defaultLabel}
                  aria-label={t("设备名称", "Device name")}
                  className={cx(FIELD_INPUT, "h-9 flex-1 basis-40")}
                />
                <button
                  type="button"
                  disabled={bindingBrowser}
                  onClick={() => void handleBindCurrentBrowser()}
                  className={cx(BTN_PRIMARY, "h-9 pointer-coarse:h-11", FOCUS_RING)}
                >
                  <ShieldCheck size={14} />
                  {bindingBrowser
                    ? t("绑定中…", "Binding…")
                    : t("绑定当前设备", "Remember this device")}
                </button>
              </div>
            </div>
          )}
        </Card>

        {canMutate && (
          <>
            <Card className="p-4">
              <div className="flex items-center gap-2">
                <Link2 size={15} className="text-foreground" />
                <h3 className="text-body font-semibold text-foreground">
                  {t("配对其他设备", "Pair another device")}
                </h3>
              </div>
              <p className="mt-1 text-caption text-muted-foreground">
                {t(
                  "生成一次性配对链接，在手机或平板上打开即可登录，不影响当前浏览器。",
                  "Create a one-time link; open it on a phone or tablet to sign in. This browser stays signed in.",
                )}
              </p>
              <div className="mt-3 grid grid-cols-1 gap-2.5 sm:grid-cols-[1fr_auto_auto]">
                <input
                  type="text"
                  value={pairLabel}
                  maxLength={80}
                  onChange={(e) => setPairLabel(e.target.value)}
                  placeholder={t("设备名称，如 iPad", "Device name, e.g. iPad")}
                  aria-label={t("设备名称", "Device name")}
                  className={cx(FIELD_INPUT, "h-9 bg-inset px-3 focus:bg-surface")}
                />
                <select
                  value={pairRole}
                  onChange={(e) => setPairRole(e.target.value === "viewer" ? "viewer" : "operator")}
                  aria-label={t("权限", "Access")}
                  className="h-9 rounded-control bg-inset px-2.5 text-caption font-medium text-foreground shadow-hairline ring-1 ring-inset ring-line focus:ring-ring focus:outline-none"
                >
                  <option value="operator">{roleWord("operator", locale)}</option>
                  <option value="viewer">{roleWord("viewer", locale)}</option>
                </select>
                <button
                  type="button"
                  disabled={mintingPair}
                  onClick={() => void handleMintPairing()}
                  className={cx(BTN_PRIMARY, "h-9 pointer-coarse:h-11", FOCUS_RING)}
                >
                  <Plus size={14} />
                  {mintingPair ? t("生成中…", "Generating…") : t("生成配对链接", "Create link")}
                </button>
              </div>
              {mintError && <NoticeBanner tone="fail" className="mt-2.5">{mintError}</NoticeBanner>}
              {minted?.token && (
                <div className="mt-3 space-y-2.5 rounded-control bg-inset p-3 shadow-hairline">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="text-caption font-semibold text-foreground">
                      {t(
                        `「${minted.device.label}」的配对链接（仅显示一次，请立即复制）`,
                        `Pairing link for "${minted.device.label}" (shown once; copy it now)`,
                      )}
                    </span>
                    <Badge tone={minted.device.role === "operator" ? "success" : "info"}>
                      {roleWord(minted.device.role, locale)}
                    </Badge>
                  </div>
                  {pairingUrl && copyRow(pairingUrl, t("复制链接", "Copy link"), true)}
                  {copyRow(minted.token, t("复制令牌", "Copy token"), false)}
                </div>
              )}
            </Card>

            <Card className="p-4">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <Laptop size={15} className="text-foreground" />
                  <h3 className="text-body font-semibold text-foreground">
                    {t("已记住的设备", "Remembered devices")}
                  </h3>
                  <Badge tone="neutral" count={devices.length} />
                </div>
                <div className="flex items-center gap-3">
                  <label className="inline-flex cursor-pointer items-center gap-1.5 text-caption text-muted-foreground select-none">
                    <input
                      type="checkbox"
                      checked={includeRevoked}
                      onChange={(e) => setIncludeRevoked(e.target.checked)}
                      className="size-3.5 rounded accent-[var(--primary)]"
                    />
                    {t("显示已吊销", "Show revoked")}
                  </label>
                  <button
                    type="button"
                    disabled={loadingDevices}
                    onClick={() => void loadDevices()}
                    aria-label={t("刷新设备列表", "Refresh devices")}
                    className={cx(BTN_SUBTLE, "bg-inset px-2 disabled:opacity-50", FOCUS_RING)}
                  >
                    <RefreshCw size={12} className={loadingDevices ? "animate-spin" : ""} />
                    {t("刷新", "Refresh")}
                  </button>
                </div>
              </div>

              {listError ? (
                <NoticeBanner tone="warn" className="mt-3">{listError}</NoticeBanner>
              ) : devices.length === 0 ? (
                <p className="mt-3 rounded-control bg-inset px-3 py-4 text-center text-caption text-muted-foreground">
                  {loadingDevices
                    ? t("正在加载设备列表…", "Loading devices…")
                    : t(
                        "还没有记住的设备。登录时勾选「记住此设备」，或在上方生成配对链接。",
                        "No remembered devices yet. Tick “Remember this device” when signing in, or create a pairing link above.",
                      )}
                </p>
              ) : (
                <ul className="mt-3 space-y-2">
                  {devices.map((device) => {
                    const revoked = device.revoked_at_ms !== null;
                    const editing = editingId === device.id;
                    const confirming = confirmRevokeId === device.id;
                    const stamps: Array<[string, number | null]> = [
                      [t("创建", "Created"), device.created_at_ms],
                      [t("最近活跃", "Last seen"), device.last_seen_at_ms],
                      ...(revoked ? [[t("吊销于", "Revoked"), device.revoked_at_ms] as [string, number | null]] : []),
                    ];
                    return (
                      <li
                        key={device.id}
                        className={cx("rounded-control bg-inset p-3 shadow-hairline", revoked && "opacity-70")}
                      >
                        <div className="flex flex-wrap items-start justify-between gap-2">
                          <div className="min-w-0 flex-1">
                            {editing ? (
                              <div className="flex flex-wrap items-center gap-1.5">
                                <input
                                  type="text"
                                  value={editLabel}
                                  maxLength={80}
                                  autoFocus
                                  onChange={(e) => setEditLabel(e.target.value)}
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter") void handleSaveRename(device.id);
                                    if (e.key === "Escape") setEditingId(null);
                                  }}
                                  aria-label={t("设备名称", "Device name")}
                                  className="h-8 min-w-0 flex-1 basis-40 rounded-control bg-surface px-2 text-label text-foreground ring-1 ring-ring focus:outline-none"
                                />
                                <button
                                  type="button"
                                  disabled={savingRenameId === device.id || !editLabel.trim()}
                                  onClick={() => void handleSaveRename(device.id)}
                                  className={cx(BTN_PRIMARY, "h-8 gap-1 px-2.5 font-medium")}
                                >
                                  <Check size={12} />
                                  {t("保存", "Save")}
                                </button>
                                <CloseBtn
                                  onClick={() => setEditingId(null)}
                                  label={t("取消", "Cancel")}
                                  size={13}
                                  className="size-8 bg-surface"
                                />
                              </div>
                            ) : (
                              <div className="flex flex-wrap items-center gap-1.5">
                                <span className="truncate text-label font-semibold text-foreground">
                                  {device.label}
                                </span>
                                <Badge tone={device.role === "operator" ? "success" : "info"}>
                                  {roleWord(device.role, locale)}
                                </Badge>
                                {device.is_current && <Badge tone="purple">{t("当前设备", "Current")}</Badge>}
                                {revoked && <Badge tone="danger">{t("已吊销", "Revoked")}</Badge>}
                              </div>
                            )}
                            <div className="mt-1 flex flex-wrap items-center gap-x-2.5 gap-y-0.5 text-micro text-faint-foreground">
                              <span className="font-mono">{device.id}</span>
                              {stamps.map(([lbl, ms]) => (
                                <span key={lbl}>
                                  {lbl} <Ago ms={ms} />
                                </span>
                              ))}
                            </div>
                            {device.user_agent && (
                              <p className="mt-1 truncate font-mono text-micro text-faint-foreground" title={device.user_agent}>
                                {device.user_agent}
                              </p>
                            )}
                          </div>

                          {!revoked && !editing && (
                            <div className="flex shrink-0 items-center gap-1.5">
                              <button
                                type="button"
                                onClick={() => {
                                  setEditingId(device.id);
                                  setEditLabel(device.label);
                                  setConfirmRevokeId(null);
                                }}
                                title={t("重命名设备", "Rename device")}
                                aria-label={t("重命名设备", "Rename device")}
                                className={cx(BTN_ICON, "size-8 bg-surface shadow-hairline", FOCUS_RING)}
                              >
                                <Pencil size={13} />
                              </button>
                              {confirming ? (
                                <div className="flex items-center gap-1">
                                  <button
                                    type="button"
                                    disabled={revokingId !== null || signOutBusy}
                                    onClick={() => void handleRevoke(device)}
                                    className={cx(BTN_DANGER, "h-8 font-semibold")}
                                  >
                                    <ShieldOff size={12} />
                                    {revokingId === device.id ? t("吊销中…", "Revoking…") : t("确认吊销", "Confirm")}
                                  </button>
                                  <CloseBtn
                                    onClick={() => setConfirmRevokeId(null)}
                                    label={t("取消吊销", "Cancel revoke")}
                                    size={13}
                                    className="size-8 bg-surface"
                                  />
                                </div>
                              ) : (
                                <button
                                  type="button"
                                  disabled={signOutBusy || revokingId !== null}
                                  onClick={() => setConfirmRevokeId(device.id)}
                                  className={cx(
                                    BTN_SUBTLE,
                                    "h-8 px-2 text-destructive hover:bg-fail-tint hover:text-destructive disabled:opacity-50",
                                    FOCUS_RING,
                                  )}
                                >
                                  <Trash2 size={12} />
                                  {t("吊销", "Revoke")}
                                </button>
                              )}
                            </div>
                          )}
                        </div>
                      </li>
                    );
                  })}
                </ul>
              )}
            </Card>
          </>
        )}
      </div>
    </Drawer>
  );
}
