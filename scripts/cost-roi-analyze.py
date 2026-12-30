#!/usr/bin/env python3
"""Zero-LLM standing fleet Token ROI & micro-bloat analyzer for Spawn (#/cost?tab=roi)."""
import argparse, json, os, pathlib, re, socket, sqlite3, statistics, sys, tempfile, time
import urllib.error, urllib.request
from collections import Counter, defaultdict
ANALYZER_VERSION = "cost-roi-v1"
DAY_MS = 86_400_000
SHELL_READ_RE = re.compile(r"(^|[;&|\s])(cat|nl|sed|head|tail|rg|grep|awk|find|ls|wc)\b")
DIR_LABELS = {
    "security_audit": "多仓安全审计与修复", "oge": "OGE 2D/3D 引擎",
    "spawn_platform": "Spawn 平台主线", "web_ui": "全站 UI 与视觉精修",
    "pa_mobile": "PA 助理与云手机测试", "graft_kv": "Graft / DirectKV 存储",
    "dsl_cairn": "DSL 意图编译与 Spec-Net", "ops_patrol": "运维守护与巡检",
    "eval_misc": "评测盘点与基建杂项",
}
ARCH_LABELS = {
    "A1": "核心功能与架构实现", "A2": "缺陷与安全 Fix 闭环", "A3": "瘦身重构与性能优化",
    "A4": "真机 E2E 与视觉验收", "B1": "首轮深度审计 (Deep1-2)", "B2": "多轮全仓复扫 (Deep3+)",
    "B3": "专项调研评测与盘点", "C1": "单轮客观核验与复核", "C2": "跨家族多轮评审与盲测",
    "D1": "巨型单会话马拉松主控", "D2": "中大型专项统筹主控", "E1": "常驻巡检与守护主控",
    "E2": "环境基建排障与配置",
}
MODEL_FAMILIES = (
    ("gpt-6.2-astra", "GPT-6.2 Astra (28.6x)"), ("deepseek-v4", "Ark DS Flash (0.6x)"),
    ("seed-serving", "CCR Seed ($0)"), ("kuka-t", "CCR Kuka-T ($0)"),
    ("opus", "Opus 5.5"), ("helium", "AGY Helium (free)"),
    ("neon", "AGY Neon (5h)"), ("hydrogen", "AGY Hydrogen (5h)"),
)

def is_free_or_cheap(src: str, model: str) -> bool:
    m, s = (model or "").lower(), (src or "").lower()
    if "gpt-6.2" in m:
        return False
    return (
        ("deepseek-v4" in m and "ark" in s)
        or "ccr" in s or "seed-serving" in m or "kuka-t" in m
        or any(k in m for k in ("helium", "3.8-flash", "flash-worker"))
    )

def ark_weight(src: str, model: str) -> float:
    m, s = (model or "").lower(), (src or "").lower()
    if "gpt-6.2-astra" in m:
        return 28.6
    if "gpt-6.2-sol" in m:
        return 7.5
    return 0.6 if ("deepseek-v4" in m and "ark" in s) else 0.0

def model_family(by_model: dict[str, int]) -> str:
    if not by_model:
        return "Other"
    m = max(by_model.items(), key=lambda x: x[1])[0].lower()
    return next((name for pat, name in MODEL_FAMILIES if pat in m), "Other")

def classify_dir(tid: str, threads: dict[str, dict]) -> str:
    t, root_id, seen = threads.get(tid, {}), tid, set()
    while root_id and root_id not in seen:
        seen.add(root_id)
        pt = (threads.get(root_id) or {}).get("parent_tid")
        if pt and pt in threads:
            root_id = pt
        else:
            break
    rt = threads.get(root_id, {})
    tl, rtl, ptl = t.get("title", "").lower(), rt.get("title", "").lower(), t.get("parent_title", "").lower()
    pn, pp = t.get("project_name", "").lower(), t.get("project_path", "").lower()
    if (pn == "oge" or "/oge" in pp or "oge" in tl or "主流敏捷开源游戏引擎" in ptl) and "全站页面" not in rtl:
        return "oge"
    if any(k in tl for k in ("audit", "red-team", "redteam", "deep-", "安全审计", "arkplan fix pr", "forged-proof")):
        return "security_audit"
    if "dsl 意图编译" in ptl or "dsl 意图编译" in rtl or "spec-net" in tl or pn == "cairn" or ".intent" in tl:
        if any(k in tl for k in ("fix pr", "fix-pr", "harden", "remediat")) and "phase" not in tl:
            return "security_audit"
        return "dsl_cairn"
    if "全站页面监测" in rtl or "布局一致性" in rtl or "creator" in tl:
        return "web_ui"
    if "让 pa 在 n252" in rtl or pn in ("pa", "mobile-sandbox", "spawn-android") or any(k in tl for k in ("云手机", "mobile-sandbox")):
        return "pa_mobile"
    if "ai native 代码管理" in rtl or pn in ("graft", "directkv") or any(k in tl for k in ("graft", "directkv")):
        return "graft_kv"
    if any(k in rtl for k in ("推进待处理线程", "节点守护", "巡检", "health check", "自动归档")):
        return "ops_patrol"
    if any(k in rtl for k in ("coze", "全局订阅", "token", "盘点", "roi", "benchmark")):
        return "eval_misc"
    if "spawn" in pn or "spawn" in tl or "spawn" in rtl or "rsi" in rtl:
        return "spawn_platform"
    return "eval_misc"

def classify_arch(tid: str, d: str, tot: int, calls: int, threads: dict[str, dict]) -> str:
    tl = threads.get(tid, {}).get("title", "").lower()
    is_root = not tid.startswith("thread:delegated-task:") and not (tid.startswith("mcp:") and not tid.startswith("mcp:launch:"))
    if is_root:
        if d == "ops_patrol":
            return "E1"
        if d == "eval_misc":
            return "B3" if any(k in tl for k in ("coze", "评测", "盘点", "token", "roi", "订阅")) else "E2"
        if tot >= 250_000_000 or calls >= 800:
            return "D1"
        if tot >= 50_000_000:
            return "D2"
    if any(k in tl for k in ("audit", "red-team", "redteam", "安全审计")) and not any(k in tl for k in ("fix pr", "fix-pr", "implement")):
        m = re.search(r"deep[- ]?(\d+)", tl)
        return "B2" if ((m and int(m.group(1)) >= 3) or any(k in tl for k in ("wave2-audit", "wave3-audit", "wave4-audit"))) else "B1"
    if any(k in tl for k in ("review", "核验", "盲测", "评委", "blind", "judge", "verify", "tier a", "vote", "投票", "x-ray")):
        return "C2" if any(k in tl for k in ("r2", "r3", "r4", "blind", "盲测", "评委", "judge", "tier a", "vote", "投票", "cross-family")) else "C1"
    if any(k in tl for k in ("deletion", "prune", "dedup", "simplify", "slim", "bloat", "瘦身", "清理", "perf")):
        return "A3"
    if any(k in tl for k in ("fix", "修复", "patch", "harden", "remediat", "p0", "p1", "hotfix")):
        return "A2"
    if any(k in tl for k in ("smoke", "e2e", "真机", "云手机", "实证", "deploy", "live", "视觉", "布局")):
        return "A4"
    return "E1" if d == "ops_patrol" else "B3" if d == "eval_misc" else "A1"

def load_t3_metadata(db_path: pathlib.Path):
    if not db_path.is_file():
        return {}, {}, None
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    cur = conn.cursor()
    projects = {r[0]: (r[1] or "", r[2] or "") for r in cur.execute("SELECT project_id, title, workspace_root FROM projection_projects")}
    threads: dict[str, dict] = {}
    for tid, pid, title, def_p, pjson, pi in cur.execute(
        "SELECT thread_id, project_id, title, default_provider, payload_json, provider_instance_id FROM orchestration_v2_projection_threads"
    ):
        pj = json.loads(pjson) if pjson else {}
        df = pj.get("delegatedFrom") or {}
        pn, pp = projects.get(pid, ("", ""))
        threads[tid] = {
            "title": title or tid, "project_name": pn, "project_path": pp,
            "provider": pi or def_p or "", "parent_tid": pj.get("parentThreadId") or df.get("threadId"),
            "parent_title": df.get("title") or "",
        }
    for ptid, ctid in cur.execute("SELECT thread_id, child_thread_id FROM orchestration_v2_projection_subagents WHERE child_thread_id IS NOT NULL"):
        if ctid in threads and not threads[ctid]["parent_tid"]:
            threads[ctid]["parent_tid"] = ptid
    native: dict[str, tuple[str, str]] = {}
    for tid, pi, pjs in cur.execute("SELECT thread_id, provider_instance_id, payload_json FROM orchestration_v2_projection_provider_threads"):
        try:
            pj = json.loads(pjs)
        except Exception:
            continue
        nid = (pj.get("nativeThreadRef") or {}).get("nativeId")
        if nid:
            native[nid] = (tid, pi or pj.get("providerInstanceId") or "")
        psid = pj.get("providerSessionId") or ""
        if ":" in psid:
            tail = psid.rsplit(":", 1)[-1]
            if len(tail) == 36 and tail not in native:
                native[tail] = (tid, pi or pj.get("providerInstanceId") or "")
    return threads, native, conn

def new_stat() -> dict:
    return {"total": 0, "free": 0, "scarce": 0, "arkw": 0.0, "gpt62": 0, "calls": 0, "sum_ctx": 0, "over_200k": 0, "by_model": defaultdict(int)}

def accumulate_usage(t3_dir: pathlib.Path, native: dict, start_7d: int, start_24h: int, end_ms: int):
    st7, st24 = defaultdict(new_stat), defaultdict(new_stat)
    raw, sources, seen_dk = {"all_7d": 0, "hit_7d": 0, "all_24h": 0, "hit_24h": 0}, [], set()
    def record(ts: int, tot: int, ctx: int, src: str, model: str, tid: str | None) -> None:
        is24 = ts >= start_24h
        raw["all_7d"] += tot
        raw["all_24h"] += tot if is24 else 0
        if not tid:
            return
        raw["hit_7d"] += tot
        raw["hit_24h"] += tot if is24 else 0
        cheap, aw, is_g62 = is_free_or_cheap(src, model), tot * ark_weight(src, model), "gpt-6.2" in (model or "").lower()
        for st in ((st7[tid], st24[tid]) if is24 else (st7[tid],)):
            st["total"] += tot
            st["free" if cheap else "scarce"] += tot
            st["arkw"] += aw
            st["gpt62"] += tot if is_g62 else 0
            st["calls"] += 1
            st["sum_ctx"] += ctx
            st["over_200k"] += 1 if ctx >= 200_000 else 0
            st["by_model"][f"{src}/{model}"] += tot
    scan_p = t3_dir / "usage-scan-cache-v18.json"
    if scan_p.is_file():
        sources.append("usage-scan-v18")
        scan = json.loads(scan_p.read_text("utf-8"))
        mlist, slist = scan.get("models") or [], scan.get("sessions") or []
        for fp, info in (scan.get("files") or {}).items():
            src = "arkPlan" if "ark-claude" in fp else "ccr" if "ccr-claude" in fp else "claudeAgent" if "astergate" in fp else "cli"
            base = os.path.splitext(os.path.basename(fp))[0]
            for r in info.get("r") or []:
                ts = r[0]
                if ts < start_7d or ts > end_ms:
                    continue
                dk = r[8] if len(r) > 8 else None
                if dk:
                    if dk in seen_dk:
                        continue
                    seen_dk.add(dk)
                model = mlist[r[1]] if isinstance(r[1], int) and r[1] < len(mlist) else str(r[1])
                sess = slist[r[2]] if isinstance(r[2], int) and r[2] < len(slist) else base
                ctx = r[3] + r[4] + r[5]
                hit = native.get(sess) or native.get(base)
                record(ts, ctx + r[6], ctx, src, model, hit[0] if hit else None)
    agy_p = t3_dir / "usage-antigravity-cache-v1.json"
    if agy_p.is_file():
        sources.append("agy-cache-v1")
        agy = json.loads(agy_p.read_text("utf-8"))
        strs = agy.get("strings") or []
        for fp, info in (agy.get("databases") or {}).items():
            ml = sorted(info.get("m") or [], key=lambda x: x[0] if x[0] is not None else -1)
            base = os.path.splitext(os.path.basename(fp))[0]
            for r in info.get("c") or []:
                ts = r[0]
                if ts < start_7d or ts > end_ms:
                    continue
                dk = r[8] if len(r) > 8 else None
                if dk:
                    if dk in seen_dk:
                        continue
                    seen_dk.add(dk)
                m = strs[r[1]] if isinstance(r[1], int) and 0 <= r[1] < len(strs) else ""
                if not m:
                    sidx = r[9] if len(r) > 9 else 0
                    for si, mi in ml:
                        if si is not None and sidx is not None and si <= sidx and isinstance(mi, int) and 0 <= mi < len(strs):
                            m = strs[mi]
                    m = m or "gemini-4-neon"
                cid = strs[r[2]] if isinstance(r[2], int) and 0 <= r[2] < len(strs) else base
                ctx = r[3] + r[4] + r[5]
                hit = native.get(cid) or native.get(base)
                record(ts, ctx + r[6], ctx, (hit[1] or "antigravity") if hit else "antigravity", m, hit[0] if hit else None)
    return st7, st24, raw, sources

def build_window(stats: dict, raw_all: int, raw_hit: int, threads: dict, conn, node: str) -> dict:
    cur = conn.cursor() if conn else None
    matched = sum(s["total"] for s in stats.values())
    free_tot, scarce_tot = sum(s["free"] for s in stats.values()), sum(s["scarce"] for s in stats.values())
    arkw_tot = int(round(sum(s["arkw"] for s in stats.values())))
    hit_pct = min(100, int(round(raw_hit * 100 / raw_all))) if raw_all > 0 else 100
    dir_agg = defaultdict(lambda: {"n": 0, "tot": 0, "free": 0, "scarce": 0, "arkw": 0.0, "top": ("", 0)})
    arch_agg = defaultdict(lambda: {"n": 0, "free": 0, "scarce": 0, "arkw": 0.0})
    g62_n, g62_raw, g62_arkw, g62_b = 0, 0, 0.0, [0, 0, 0]
    bench_groups, marathons, bloat_cands = defaultdict(list), [], []
    for tid, s in stats.items():
        d = classify_dir(tid, threads)
        a = classify_arch(tid, d, s["total"], s["calls"], threads)
        title = threads.get(tid, {}).get("title", tid)[:72]
        da, aa = dir_agg[d], arch_agg[a]
        da["n"] += 1; da["tot"] += s["total"]; da["free"] += s["free"]; da["scarce"] += s["scarce"]; da["arkw"] += s["arkw"]
        if s["total"] > da["top"][1]:
            da["top"] = (title, s["total"])
        aa["n"] += 1; aa["free"] += s["free"]; aa["scarce"] += s["scarce"]; aa["arkw"] += s["arkw"]
        if s["gpt62"] > 0:
            g62_n += 1; g62_raw += s["gpt62"]; g62_arkw += s["gpt62"] * 28.6
            idx = 0 if (a in ("C1", "C2") or s["gpt62"] < 3_000_000) else 1 if (a == "A2" or any(k in title.lower() for k in ("p0", "crash", "wal", "deadlock", "race"))) else 2
            g62_b[idx] += s["gpt62"]
        opct = min(100, int(round(s["over_200k"] * 100 / max(1, s["calls"]))))
        if s["total"] >= 150_000_000 and (s["calls"] >= 200 or opct >= 25):
            marathons.append((s["total"], tid, title, s["calls"], int(s["sum_ctx"] / max(1, s["calls"]) / 1000), opct))
        if s["total"] >= 15_000_000 and a not in ("D1", "D2", "E1"):
            bloat_cands.append((s["total"], tid, title, s["calls"]))
        if s["total"] < 300_000_000 and a in ("A1", "A2", "A3", "C1", "C2"):
            bench_groups[(threads.get(tid, {}).get("project_name") or d, "review" if a in ("C1", "C2") else "coding", model_family(s["by_model"]))].append((tid, s))
    marathon_rows = []
    for tot, tid, title, calls, avg_k, opct in sorted(marathons, reverse=True)[:8]:
        h_msg = w_msg = 0
        if cur:
            for (pjs,) in cur.execute("SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=? AND type='user_message'", (tid,)):
                if any(k in (pjs or "") for k in ("[T3 Code:", "Delegated task", "scheduled", "Cron")):
                    w_msg += 1
                else:
                    h_msg += 1
        marathon_rows.append({"title": title, "total_tokens": tot, "calls": calls, "avg_ctx_k": avg_k, "pct_over_200k": opct, "human_msgs": h_msg, "wake_msgs": w_msg, "node": node})
    bloat_rows = []
    if cur:
        for tot, tid, title, calls in sorted(bloat_cands, reverse=True)[:25]:
            read_c, out_b, dup_map = 0, 0, Counter()
            for pjs, iwo in cur.execute("SELECT payload_json, inline_work_output FROM orchestration_v2_projection_turn_items WHERE thread_id=? AND type='command_execution'", (tid,)):
                try:
                    pj = json.loads(pjs) if pjs else {}
                except Exception:
                    pj = {}
                cmd = pj.get("input") or pj.get("command") or pj.get("commandLine") or ""
                if isinstance(cmd, dict):
                    cmd = cmd.get("command") or cmd.get("cmd") or ""
                if SHELL_READ_RE.search(str(cmd).lower()):
                    read_c += 1
                sig = re.sub(r"\s+", " ", str(cmd))[:60]
                if sig:
                    dup_map[sig] += 1
                out_b += len(str(iwo or pj.get("output") or "").encode("utf-8", errors="ignore"))
            dups, out_kb = sum(v - 1 for v in dup_map.values() if v > 1), int(out_b / 1024)
            if read_c >= 15 or dups >= 10 or out_kb >= 250:
                pat = "shell-read 刷屏" if read_c >= max(15, dups) else "重复轮询命令" if dups >= 10 else "大输出回灌"
                bloat_rows.append({"title": title, "total_tokens": tot, "calls": calls, "read_cmds": read_c, "dup_cmds": dups, "stdout_kb": out_kb, "pattern": pat})
            if len(bloat_rows) >= 8:
                break
    bench_rows = []
    for (repo, kind, fam), items in sorted(bench_groups.items(), key=lambda x: -len(x[1])):
        if len(items) < 3 or len(bench_rows) >= 10:
            continue
        ok = tot_r = 0
        if cur:
            tids = [t for t, _ in items]
            for (st,) in cur.execute(f"SELECT status FROM orchestration_v2_projection_runs WHERE thread_id IN ({','.join('?' * len(tids))})", tids):
                tot_r += 1
                ok += 1 if st == "completed" else 0
        bench_rows.append({
            "repo": repo[:24], "task_kind": kind, "model": fam, "samples": len(items),
            "median_tokens": int(statistics.median(s["total"] for _, s in items)),
            "median_calls": int(statistics.median(s["calls"] for _, s in items)),
            "median_ark_weighted": int(statistics.median(s["arkw"] for _, s in items)),
            "pass_pct": min(100, int(round(ok * 100 / max(1, tot_r)))) if tot_r else 100,
        })
    p0 = min(100, int(round(g62_b[0] * 100 / g62_raw))) if g62_raw > 0 else 0
    p1 = min(100 - p0, int(round(g62_b[1] * 100 / g62_raw))) if g62_raw > 0 else 0
    p2 = max(0, min(100 - p0 - p1, int(round(g62_b[2] * 100 / g62_raw)))) if g62_raw > 0 else 0
    actions = []
    if p2 >= 20 and g62_raw >= 30_000_000:
        actions.append(f"GPT-6.2 常规误用占比 {p2}%（{g62_raw/1e6:.1f}M 原始），常规编码切至 Ark DS Flash 0.6x")
    if marathon_rows:
        m0 = marathon_rows[0]
        actions.append(f"超长会话 {m0['title']} 有 {m0['pct_over_200k']}% 调用 ≥200k，按里程碑切新会话")
    if bloat_rows:
        b0 = bloat_rows[0]
        actions.append(f"工具刷屏热点 {b0['title']} 含 {b0['read_cmds']} 次 shell 读码 / {b0['dup_cmds']} 次重复命令，改用原生 Read/Edit")
    if not actions:
        actions.append("当前窗口路由与上下文纪律健康，保持 DS Flash 0.6x 优先与里程碑换会话")
    return {
        "matched_tokens": matched, "threads_analyzed": len(stats), "match_rate_pct": hit_pct,
        "free_cheap_tokens": free_tot, "scarce_tokens": scarce_tot, "ark_weighted_tokens": arkw_tot,
        "directions": [
            {"id": d, "label": DIR_LABELS.get(d, d), "threads": v["n"], "total_tokens": v["tot"],
             "free_cheap_tokens": v["free"], "scarce_tokens": v["scarce"], "ark_weighted_tokens": int(round(v["arkw"])),
             "top_case": v["top"][0], "note": f"低倍 {int(round(v['free']*100/max(1,v['tot'])))}%"}
            for d, v in sorted(dir_agg.items(), key=lambda x: -x[1]["tot"])[:12]
        ],
        "archetypes": [
            {"code": c, "label": ARCH_LABELS.get(c, c), "threads": v["n"],
             "free_cheap_tokens": v["free"], "scarce_tokens": v["scarce"], "ark_weighted_tokens": int(round(v["arkw"]))}
            for c, v in sorted(arch_agg.items(), key=lambda x: -(x[1]["free"] + x[1]["scarce"]))[:14]
        ],
        "marathons": marathon_rows,
        "gpt62": {"total_threads": g62_n, "total_raw_tokens": g62_raw, "total_ark_weighted": int(round(g62_arkw)),
                  "micro_review_pct": p0, "hard_p0_pct": p1, "routine_misuse_pct": p2},
        "model_bench": bench_rows, "tool_bloat": bloat_rows, "actions": actions[:8],
    }

def analyze(t3_dir: pathlib.Path, node: str, now_ms: int | None = None) -> dict:
    end_ms = now_ms if now_ms is not None else int(time.time() * 1000)
    threads, native, conn = load_t3_metadata(t3_dir / "statev2.sqlite")
    try:
        st7, st24, raw, srcs = accumulate_usage(t3_dir, native, end_ms - 7 * DAY_MS, end_ms - DAY_MS, end_ms)
        w7 = build_window(st7, raw["all_7d"], raw["hit_7d"], threads, conn, node)
        w24 = build_window(st24, raw["all_24h"], raw["hit_24h"], threads, conn, node)
    finally:
        if conn:
            conn.close()
    alerts = (
        int(w7["gpt62"]["routine_misuse_pct"] >= 25 and w7["gpt62"]["total_raw_tokens"] >= 50_000_000)
        + int(len(w24["marathons"]) >= 2 or len(w7["marathons"]) >= 4)
        + int(len(w7["tool_bloat"]) >= 3)
        + int(w24["matched_tokens"] > 0 and (w24["scarce_tokens"] * 100 / w24["matched_tokens"]) >= 35)
    )
    health = {"kind": "Alert", "alerts": alerts} if alerts >= 2 else {"kind": "Watch", "alerts": alerts} if alerts == 1 else {"kind": "Healthy"}
    fp7 = int(round(w7["free_cheap_tokens"] * 100 / max(1, w7["matched_tokens"])))
    summary = f"7d 归集 {w7['matched_tokens']/1e9:.2f}B（低倍/免费 {fp7}%），24h {w24['matched_tokens']/1e9:.2f}B；GPT-6.2 常规误用 {w7['gpt62']['routine_misuse_pct']}%，超长会话 {len(w7['marathons'])} 项，刷屏热点 {len(w7['tool_bloat'])} 项"
    return {
        "generated_at_ms": end_ms, "analyzer_version": ANALYZER_VERSION,
        "sources": [f"{node}:{s}" for s in (["t3-sqlite"] + srcs)][:24],
        "health": health, "summary": summary, "window_7d": w7, "window_24h": w24,
    }

def read_ingest_token() -> str:
    for key in ("SPAWN_COST_ROI_TOKEN_FILE", "SPAWN_GRAFT_MONITOR_TOKEN_FILE"):
        p = os.environ.get(key, "").strip()
        if p and os.path.isfile(p):
            return pathlib.Path(p).read_text("utf-8").strip()
    return os.environ.get("SPAWN_GRAFT_MONITOR_TOKEN", "").strip()

def write_atomic_0600(path: pathlib.Path, payload: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".cost-roi-", dir=str(path.parent))
    try:
        os.chmod(fd, 0o600)
        with os.fdopen(fd, "wb") as f:
            f.write(payload)
        os.replace(tmp, path)
    except Exception:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise

def push_snapshot(base_url: str, payload: bytes) -> dict:
    tok = read_ingest_token()
    if not tok:
        raise RuntimeError("missing ingest token (set SPAWN_COST_ROI_TOKEN_FILE or SPAWN_GRAFT_MONITOR_TOKEN_FILE)")
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}/api/cost/roi", data=payload, method="POST",
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {tok}", "User-Agent": "spawn-cost-roi/1.0"},
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"POST /api/cost/roi failed with HTTP {e.code}") from None

def main() -> int:
    ap = argparse.ArgumentParser(description="Standing zero-LLM Token ROI analyzer")
    ap.add_argument("--t3-dir", default=os.path.expanduser("~/.t3/userdata"))
    ap.add_argument("--node", default=socket.gethostname().split(".")[0])
    ap.add_argument("--now-ms", type=int, default=None)
    ap.add_argument("--out", default="")
    ap.add_argument("--push", default="")
    args = ap.parse_args()
    snap = analyze(pathlib.Path(args.t3_dir), args.node, args.now_ms)
    payload = json.dumps(snap, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if args.out:
        write_atomic_0600(pathlib.Path(args.out), payload)
    if args.push:
        res = push_snapshot(args.push, payload)
        print(f"cost-roi pushed ok: threads_7d={res.get('threads_7d')} threads_24h={res.get('threads_24h')} bytes={len(payload)}")
    elif not args.out:
        sys.stdout.buffer.write(payload + b"\n")
    else:
        print(f"cost-roi wrote {args.out}: threads_7d={snap['window_7d']['threads_analyzed']} bytes={len(payload)}")
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
