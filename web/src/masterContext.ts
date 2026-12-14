export type MasterContext =
  | { kind: "feature"; id: string; title?: string }
  | { kind: "mission"; id: number; title?: string }
  | { kind: "friction"; bucket: string; remediation?: string }
  | { kind: "alert"; id: string; severity?: string };

export function formatMasterContextChip(context: MasterContext, locale: "zh" | "en" = "en"): string {
  const zh = locale === "zh";
  switch (context.kind) {
    case "feature":
      return [zh ? "功能" : "Feature", context.id, context.title].filter(Boolean).join(" · ");
    case "mission":
      return [zh ? `任务 #${context.id}` : `Mission #${context.id}`, context.title].filter(Boolean).join(" · ");
    case "friction":
      return [zh ? "系统摩擦" : "Friction", context.bucket, context.remediation].filter(Boolean).join(" · ");
    case "alert":
      return [zh ? "告警" : "Alert", context.id, context.severity].filter(Boolean).join(" · ");
  }
}

const MASTER_CONTEXT_EVENT = "spawn:master-context";

export function openMasterWithContext(context?: MasterContext): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent<MasterContext | undefined>(MASTER_CONTEXT_EVENT, { detail: context }));
  }
}

export function subscribeMasterContext(listener: (context: MasterContext | undefined) => void): () => void {
  if (typeof window === "undefined") return () => {};
  const handle = (event: Event) => {
    listener((event as CustomEvent<MasterContext | null | undefined>).detail ?? undefined);
  };
  window.addEventListener(MASTER_CONTEXT_EVENT, handle);
  return () => window.removeEventListener(MASTER_CONTEXT_EVENT, handle);
}
