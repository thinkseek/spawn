import { ShieldAlert, ShieldCheck } from "lucide-react";

import type { CairnProof } from "../../features";
import { useLocale } from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";
import { Card, CardContent, CardHeader } from "../ui/card";

/** Derive display counts and status tone from normalized `cairn_proof`. */
export function cairnProofSummary(proof: CairnProof): { ok: number; total: number; tone: BadgeTone; failing: string[] } {
  const total = proof.kernels_total ?? proof.kernels.length;
  const ok = proof.kernels_ok ?? proof.kernels.filter((k) => k.verified_ok).length;
  const failing = proof.kernels.filter((k) => !k.verified_ok).map((k) => k.kernel);
  const tone: BadgeTone = proof.verified_ok && ok === total ? "success" : ok === 0 ? "danger" : "warning";
  return { ok, total, tone, failing };
}

/** Unified offline SHA-256 verification status for all 11 Cairn proof kernels. */
export function CairnProofCard({ proof }: { proof: CairnProof }) {
  const { t } = useLocale();
  const { ok, total, tone, failing } = cairnProofSummary(proof);
  const label = total > 0
    ? t(`${ok}/${total} 内核已验证`, `${ok}/${total} kernels verified`)
    : proof.verified_ok ? t(`${proof.units} 单元已验证`, `${proof.units} units verified`) : t("校验未通过", "Verification failed");
  const desc = failing.length > 0
    ? t(`失败内核：${failing.join(", ")}`, `Failing: ${failing.join(", ")}`)
    : proof.verified_cases != null
      ? t(`Intent ${proof.verified_cases} 用例 · 离线 SHA-256`, `Intent ${proof.verified_cases} cases · offline SHA-256`)
      : t("离线 SHA-256 校验", "Offline SHA-256 verification");
  const Icon = proof.verified_ok ? ShieldCheck : ShieldAlert;

  return (
    <Card as="section" data-testid="cairn-proof-card" className="w-full min-w-0">
      <CardHeader
        title={t("Cairn 证明链", "Cairn proof chain")}
        description={desc}
        icon={<Icon size={16} aria-hidden="true" />}
        action={<Badge tone={tone}>{label}</Badge>}
      />
      {proof.kernels.length > 0 && (
        <CardContent>
          <ul className="flex flex-col divide-y divide-surface-border">
            {proof.kernels.map((k) => {
              const hash = k.rust_sha256 ?? k.canonical_ir_sha256 ?? k.release_llvm_ir_sha256;
              return (
                <li key={k.kernel} data-cairn-kernel={k.kernel} data-cairn-ok={k.verified_ok ? "true" : "false"} className="flex min-w-0 items-center gap-2 py-1.5 text-caption">
                  <span className="min-w-0 flex-1 truncate font-medium text-foreground" title={k.proof}>{k.kernel}</span>
                  {k.verified_cases != null && <span className="tnum shrink-0 text-micro text-faint-foreground" title={t("已证明用例数", "Verified cases")}>{k.verified_cases.toLocaleString()}</span>}
                  {hash && <span className="hidden shrink-0 font-mono text-micro text-faint-foreground sm:inline" title={hash}>{hash.slice(0, 8)}</span>}
                  <Badge tone={k.verified_ok ? "success" : "danger"} title={k.reason ?? undefined} className="shrink-0">
                    {k.verified_ok ? t("通过", "ok") : k.reason ?? t("失败", "fail")}
                  </Badge>
                </li>
              );
            })}
          </ul>
        </CardContent>
      )}
    </Card>
  );
}
