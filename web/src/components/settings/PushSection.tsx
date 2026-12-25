// Owner opt-in card for mobile terminal Web Push. This is a device preference,
// not a Keep subscription, so it lives on the policies/access page, never on
// the strictly read-only Subscriptions view.
import { useEffect, useState } from "react";

import { disableBrowserPush, fetchPushConfig, pushSupported, registerBrowserPush, setPushEnabled } from "../../push.ts";
import { Card, CardHeader } from "../ui/card.tsx";
import { useLocale } from "../ui.tsx";

export function PushSection(p: { readOnly: boolean }) {
  const { t } = useLocale();
  const [enabled, setEnabled] = useState(false);
  const [key, setKey] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  const supported = pushSupported();

  useEffect(() => {
    let alive = true;
    void fetchPushConfig().then((config) => {
      if (!alive || !config) return;
      setEnabled(config.enabled);
      setKey(config.vapid_public_key);
    });
    return () => { alive = false; };
  }, []);

  async function toggle(next: boolean) {
    if (p.readOnly || busy || !supported) return;
    setBusy(true);
    setNote(null);
    try {
      if (next) {
        const permission = await Notification.requestPermission();
        if (permission !== "granted") {
          setNote(t("通知权限被拒绝", "Notification permission denied"));
          return;
        }
        if (!key) {
          setNote(t("服务端尚未生成 VAPID 密钥，请稍后重试", "VAPID key not ready; retry shortly"));
          return;
        }
        const subscription = await registerBrowserPush(key);
        if (!subscription) {
          setNote(t("浏览器不支持推送订阅", "Browser could not create a push subscription"));
          return;
        }
        const status = await setPushEnabled(true);
        if (status >= 200 && status < 300) setEnabled(true);
        else setNote(t("启用失败", "Could not enable push"));
      } else {
        await disableBrowserPush();
        setEnabled(false);
      }
    } catch {
      setNote(t("推送设置失败", "Push settings failed"));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader
        title={t("手机终态推送", "Mobile terminal push")}
        description={t(
          "任务交付、失败或需要决定时，通过标准 Web Push 推送到本设备；载荷仅含标题、状态、成本与证据链接。默认关闭。",
          "Notify this device on delivered/failed/needs-decision tasks via standard Web Push. Payload keeps title, status, cost and evidence link only. Off by default.",
        )}
        action={
          <button
            type="button"
            role="switch"
            aria-checked={enabled}
            disabled={p.readOnly || busy || !supported}
            onClick={() => void toggle(!enabled)}
            className={
              "pointer-coarse:h-11 relative h-7 w-12 shrink-0 rounded-full transition-colors disabled:opacity-50 " +
              (enabled ? "bg-primary" : "bg-surface-hover border border-surface-border")
            }
          >
            <span
              className={
                "absolute top-0.5 h-6 w-6 rounded-full bg-surface shadow-hairline transition-transform " +
                (enabled ? "translate-x-[22px]" : "translate-x-0.5")
              }
            />
          </button>
        }
      >
        {note && <p className="text-micro text-warning">{note}</p>}
        {!supported && (
          <p className="text-micro text-muted-foreground">
            {t("当前浏览器/非安全上下文不支持 Web Push", "Web Push unavailable in this browser or context")}
          </p>
        )}
      </CardHeader>
    </Card>
  );
}
