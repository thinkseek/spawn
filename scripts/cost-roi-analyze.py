#!/usr/bin/env python3
"""Zero-LLM standing fleet Token ROI, model clarity & micro-bloat analyzer (#/cost?tab=roi)."""

import argparse, datetime, json, os, pathlib, re, socket, sqlite3, statistics, subprocess, sys, tempfile, time
import urllib.error, urllib.request
from collections import Counter, defaultdict

ANALYZER_VERSION = "cost-roi-v2"
DAY_MS = 86_400_000
SHELL_READ_RE = re.compile(r"(^|[;&|\s])(cat|nl|sed|head|tail|rg|grep|awk|find|ls|wc)\b")
PATH_REPO_RE = re.compile(r"/(?:projects|t3-repos|repos)/([A-Za-z0-9_.-]+)/")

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
LOCAL_REPOS = {
    "oge": ("/data01/t3-repos/oge", None, "oge"),
    "oge-games": ("/home/tiger/projects/oge-games", "thinkseek/oge-games", "oge"),
    "spawn": ("/home/tiger/projects/spawn", "thinkseek/spawn", "spawn_platform"),
    "spawn-node": ("/home/tiger/projects/spawn-node", "thinkseek/spawn-node", "spawn_platform"),
    "spawn-gate": ("/data01/t3-repos/spawn-gate", "thinkseek/spawn-gate", "spawn_platform"),
    "pa": ("/home/tiger/projects/pa", "thinkseek/pa", "pa_mobile"),
    "mobile-sandbox": ("/home/tiger/projects/mobile-sandbox", "thinkseek/mobile-sandbox", "pa_mobile"),
    "spawn-android": ("/data01/autoprogram/repos/spawn-android", "thinkseek/spawn-android", "pa_mobile"),
    "graft": ("/home/tiger/projects/graft", "thinkseek/graft", "graft_kv"),
    "directkv": ("/home/tiger/projects/directkv", None, "graft_kv"),
    "cairn": ("/home/tiger/projects/cairn", "thinkseek/cairn", "dsl_cairn"),
    "creator": ("/home/tiger/projects/creator", "thinkseek/creator", "web_ui"),
}
HARD_P0_KEYS = ("p0", "crash", "wal", "deadlock", "race", "leak", "apparmor", "security", "corrupt", "verify_chain", "eval harness", "warm runtime", "isolation", "fencing")


def canonical_model(src: str, model: str) -> tuple[str, str, str, int, bool]:
    """Return (display_model, channel, tier_kind, mult_x10, is_free_or_cheap)."""
    m, s = (model or "").lower(), (src or "").lower()
    if "gpt-6.2-astra" in m:
        return ("GPT-6.2 Astra (28.6×)", "Ark Agent Plan", "HighMult", 286, False)
    if "gpt-6.2-sol" in m:
        return ("GPT-6.2 Sol (7.5×)", "Ark Agent Plan", "HighMult", 75, False)
    if "kimi-k3-2-flash" in m or "kimi-k3.2-flash" in m:
        return ("Kimi K3.2 Flash (免费直连)", "Ark 直连", "Free", 0, True)
    if any(k in m for k in ("deepseek-v4", "deepseek_v4", "deepseek-flash", "deepseek-v4p1")):
        ch = "Ark Agent Plan" if "ark" in s else "Ark / 直连"
        return ("Ark DS Flash (0.6×)", ch, "CheapPlan", 6, True)
    if "seed-serving" in m or ("ccr" in s and "seed" in m):
        return ("Seed Dev (内网 $0)", "CCR 内网", "Free", 0, True)
    if "seed-evolving" in m:
        return ("Doubao Seed (低倍)", "Ark 通道", "CheapPlan", 6, True)
    if "kuka-t" in m:
        return ("Kuka-T (内网 $0)", "CCR 内网", "Free", 0, True)
    if any(k in m for k in ("helium", "3.8-flash", "flash-worker")):
        return ("Gemini Helium (免费)", "AGY / ANO", "Free", 0, True)
    if any(k in m for k in ("neon", "hydrogen", "carbon", "orchestrator")):
        return ("Gemini Neon/Hydrogen (5h)", "AGY / ANO", "ScarceQuota", 0, False)
    if "opus" in m or "sonnet" in m:
        return ("Claude Opus/Sonnet (限额)", "AGY 三方", "Retired", 0, False)
    if any(k in m for k in ("glm-5", "kimi", "gpt-6.3", "coze", "grok")):
        return ("已停用过渡模型 (GLM/Kimi/6.3)", "已下线通道", "Retired", 0, False)
    if "ark" in s:
        return (f"Ark/{model}", "Ark Agent Plan", "CheapPlan", 6, True)
    return (model or "unknown", src or "other", "ScarceQuota", 0, False)


def normalize_repo_name(raw: str) -> str:
    r = (raw or "").strip().lower()
    if not r or r in ("tiger", "no project", ".t3-e2e-probe", "home", "tmp"):
        return ""
    if r == "oge":
        return "oge"
    if "spawn-node" in r or "node-locale" in r:
        return "spawn-node"
    if "spawn-gate" in r:
        return "spawn-gate"
    if "spawn-android" in r:
        return "spawn-android"
    if any(k in r for k in ("spawn", "wave4-", "keep-k2b", "bloat-")):
        return "spawn"
    for known in ("mobile-sandbox", "directkv", "graft", "cairn", "creator", "pa", "media"):
        if r == known or r.startswith(f"{known}-"):
            return known
    return r


def infer_repo(tid: str, threads: dict[str, dict], file_repos: dict[str, str]) -> str:
    t = threads.get(tid, {})
    for cand in (t.get("project_name", ""), file_repos.get(tid, "")):
        nr = normalize_repo_name(cand)
        if nr:
            return nr
    m = PATH_REPO_RE.search(t.get("project_path", ""))
    if m:
        nr = normalize_repo_name(m.group(1))
        if nr:
            return nr
    tl = t.get("title", "").lower()
    for pat, name in (
        (r"\boge\b|灰烬钟楼|2d/3d|tilemap|sprite", "oge"),
        (r"spawn-node", "spawn-node"),
        (r"spawn-gate", "spawn-gate"),
        (r"spawn-android", "spawn-android"),
        (r"mobile-sandbox|云手机", "mobile-sandbox"),
        (r"directkv", "directkv"),
        (r"\bgraft\b|ai native 代码管理", "graft"),
        (r"\bcairn\b|\.intent|spec-net|intentspec", "cairn"),
        (r"\bcreator\b", "creator"),
        (r"\bpa\b|pa-|pa修|pa ", "pa"),
        (r"\bspawn\b|rsi|track [12]|web push|scorecard|grading", "spawn"),
    ):
        if re.search(pat, tl):
            return name
    return ""


def get_root_id(tid: str, threads: dict[str, dict]) -> str:
    cur_id, seen = tid, set()
    while cur_id and cur_id not in seen:
        seen.add(cur_id)
        pt = (threads.get(cur_id) or {}).get("parent_tid")
        if pt and pt in threads:
            cur_id = pt
        else:
            break
    return cur_id


def classify_dir(tid: str, repo: str, threads: dict[str, dict]) -> str:
    t = threads.get(tid, {})
    rtid = get_root_id(tid, threads)
    rt = threads.get(rtid, {})
    tl, rtl, ptl = t.get("title", "").lower(), rt.get("title", "").lower(), t.get("parent_title", "").lower()
    is_child = tid != rtid or bool(t.get("parent_tid")) or tid.startswith(("thread:delegated-task:", "mcp:"))

    if any(k in tl for k in ("audit", "red-team", "redteam", "deep-", "安全审计", "arkplan fix pr", "forged-proof", "wave2-audit", "wave3-audit")):
        return "security_audit"
    if "dsl 意图编译" in ptl and any(k in tl for k in ("fix pr", "fix-pr", "harden", "remediat")) and not any(k in tl for k in ("phase", ".intent", "obs pr", "delivery outcome")):
        return "security_audit"
    if (repo == "oge" or "oge" in tl or "主流敏捷开源游戏引擎" in ptl) and "全站页面" not in rtl:
        return "oge"
    if any(k in tl for k in ("全站页面监测", "全站 ui", "布局一致性", "l3_crafted", "ui craft", "网站字体", "视觉与布局")) or repo in ("creator", "media"):
        return "web_ui"
    if any(k in tl for k in ("coze", "全局订阅", "token 消耗", "用量盘点", "最佳大模型论文", "修复安卓配置网络切换", "新 gcp 赠金")):
        return "eval_misc"
    if repo in ("pa", "mobile-sandbox", "spawn-android") or any(k in tl for k in ("云手机", "mobile-sandbox", "pa修", "pa-", "pa wave", "让 pa 在 n252")):
        return "pa_mobile"
    if repo in ("graft", "directkv") or any(k in tl for k in ("graft", "directkv", "ai native 代码管理")):
        return "graft_kv"
    if repo == "cairn" or any(k in tl for k in (".intent", "intentspec", "refinementedge", "spec-net", "dsl 意图编译")):
        return "dsl_cairn"
    if any(k in tl for k in ("推进待处理线程", "节点守护", "健康巡检", "health check", "自动归档", "watchdog", "日常任务")):
        return "ops_patrol"
    if repo in ("spawn", "spawn-node", "spawn-gate") or any(k in tl for k in ("待启动与优化", "track 1", "track 2", "web push", "rsi基建", "触发式待命守护", "原始 session", "spawn obs", "delivery outcome", "gate scopes")):
        return "spawn_platform"
    # Root fallback only when child itself had no explicit domain marker
    if "全站页面监测" in rtl:
        return "web_ui"
    if "让 pa 在 n252" in rtl:
        return "pa_mobile"
    if "ai native 代码管理" in rtl:
        return "graft_kv"
    if "dsl 意图编译" in rtl or "dsl 意图编译" in ptl:
        return "dsl_cairn"
    if any(k in rtl for k in ("推进待处理线程", "节点守护", "巡检", "health check")) and not is_child:
        return "ops_patrol"
    if any(k in rtl for k in ("待启动与优化", "rsi基建", "触发式待命守护", "spawn")):
        return "spawn_platform"
    if any(k in rtl for k in ("coze", "全局订阅", "token", "盘点", "roi")):
        return "eval_misc"
    return "ops_patrol" if any(k in rtl for k in ("推进待处理线程", "节点守护", "巡检")) else "eval_misc"


def is_root_thread(tid: str) -> bool:
    return not tid.startswith("thread:delegated-task:") and not (tid.startswith("mcp:") and not tid.startswith("mcp:launch:"))


def classify_arch(tid: str, d: str, tot: int, calls: int, threads: dict[str, dict]) -> str:
    tl = threads.get(tid, {}).get("title", "").lower()
    if is_root_thread(tid):
        if d == "ops_patrol":
            return "E1"
        if d == "eval_misc":
            return "B3" if any(k in tl for k in ("coze", "评测", "盘点", "token", "roi", "订阅", "论文")) else "E2"
        if tot >= 250_000_000 or calls >= 800:
            return "D1"
        if tot >= 50_000_000:
            return "D2"
    if any(k in tl for k in ("audit", "red-team", "redteam", "安全审计")) and not any(k in tl for k in ("fix pr", "fix-pr", "implement")):
        m = re.search(r"deep[- ]?(\d+)", tl)
        return "B2" if ((m and int(m.group(1)) >= 3) or any(k in tl for k in ("wave2-audit", "wave3-audit", "wave4-audit"))) else "B1"
    is_impl = any(k in tl for k in ("implement ", "impl ", "impl(", "feat(", "fix #", "fix pr", "fix-pr", "w1 ", "w2 ", "w3 ", "w4 ", "w5 ", "w6 ", "w7 ", "w8 ", "w10 "))
    if not is_impl and any(k in tl for k in ("review", "核验", "盲测", "评委", "blind", "judge", "tier a", "vote", "投票", "x-ray", "re-check")):
        return "C2" if any(k in tl for k in ("r2", "r3", "r4", "r5", "r6", "blind", "盲测", "评委", "judge", "tier a", "vote", "投票", "cross-family")) else "C1"
    if any(k in tl for k in ("deletion", "prune", "dedup", "simplify", "slim", "bloat", "瘦身", "清理", "perf")):
        return "A3"
    if any(k in tl for k in ("fix", "修复", "patch", "harden", "remediat", "p0", "p1", "hotfix")):
        return "A2"
    if any(k in tl for k in ("smoke", "e2e", "真机", "云手机", "实证", "deploy", "live", "视觉", "布局")):
        return "A4"
    return "E1" if d == "ops_patrol" else "B3" if d == "eval_misc" else "A1"


def parse_iso_ms(s: str | None) -> int:
    if not s:
        return 0
    try:
        return int(datetime.datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp() * 1000)
    except Exception:
        return 0


def load_t3_metadata(db_path: pathlib.Path):
    if not db_path.is_file():
        return {}, {}, {}, None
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
    fc_counts: dict[str, Counter] = defaultdict(Counter)
    for tid, fname in cur.execute("SELECT thread_id, json_extract(payload_json, '$.fileName') FROM orchestration_v2_projection_turn_items WHERE type='file_change'"):
        if not fname:
            continue
        m = PATH_REPO_RE.search(str(fname))
        if m:
            nr = normalize_repo_name(m.group(1))
            if nr:
                fc_counts[tid][nr] += 1
    file_repos = {tid: c.most_common(1)[0][0] for tid, c in fc_counts.items() if c}
    return threads, native, file_repos, conn


def fetch_pr_outputs(end_ms: int, skip_git: bool = False) -> tuple[dict[str, int], dict[str, int], dict[str, int]]:
    """Return (dir_7d_prs, dir_24h_prs, day_prs) using fast local git + optional gh pr list."""
    d7, d24, by_day = Counter(), Counter(), Counter()
    if skip_git:
        return dict(d7), dict(d24), dict(by_day)
    now_dt = datetime.datetime.fromtimestamp(end_ms / 1000, tz=datetime.timezone.utc)
    s7_iso = (now_dt - datetime.timedelta(days=7)).strftime("%Y-%m-%dT%H:%M:%SZ")
    s24_iso = (now_dt - datetime.timedelta(days=1)).strftime("%Y-%m-%dT%H:%M:%SZ")
    s7_day = s7_iso[:10]
    for repo_key, (local_p, gh_repo, d_id) in LOCAL_REPOS.items():
        counted = False
        if gh_repo:
            try:
                out = subprocess.check_output(
                    ["gh", "pr", "list", "--repo", gh_repo, "--state", "merged", "--search", f"merged:>={s7_day}", "--limit", "500", "--json", "mergedAt"],
                    text=True, timeout=8, stderr=subprocess.DEVNULL,
                )
                for item in json.loads(out):
                    ma = item.get("mergedAt") or ""
                    if ma >= s7_iso:
                        d7[d_id] += 1
                        by_day[ma[:10]] += 1
                        if ma >= s24_iso:
                            d24[d_id] += 1
                counted = True
            except (subprocess.SubprocessError, OSError, ValueError):
                counted = False
        if not counted and pathlib.Path(local_p).is_dir():
            try:
                out = subprocess.check_output(
                    ["git", "-C", local_p, "log", "--first-parent", f"--since={s7_iso}", "--format=%cI"],
                    text=True, timeout=5, stderr=subprocess.DEVNULL,
                )
                for line in out.splitlines():
                    ts = line.strip()
                    if not ts:
                        continue
                    dt = datetime.datetime.fromisoformat(ts.replace("Z", "+00:00")).astimezone(datetime.timezone.utc)
                    iso = dt.strftime("%Y-%m-%dT%H:%M:%SZ")
                    if iso >= s7_iso:
                        d7[d_id] += 1
                        by_day[iso[:10]] += 1
                        if iso >= s24_iso:
                            d24[d_id] += 1
            except (subprocess.SubprocessError, OSError, ValueError):
                counted = False
    return dict(d7), dict(d24), dict(by_day)


def new_stat() -> dict:
    return {"total": 0, "free": 0, "scarce": 0, "arkw": 0.0, "gpt62": 0, "calls": 0, "sum_ctx": 0, "over_200k": 0, "by_model": defaultdict(int), "by_model_calls": defaultdict(int)}


def accumulate_usage(t3_dir: pathlib.Path, native: dict, start_7d: int, start_24h: int, end_ms: int):
    st7, st24 = defaultdict(new_stat), defaultdict(new_stat)
    raw, sources, seen_dk = {"all_7d": 0, "hit_7d": 0, "all_24h": 0, "hit_24h": 0}, [], set()
    daily = defaultdict(lambda: {"matched": 0, "free": 0, "gpt62": 0})

    def record(ts: int, tot: int, ctx: int, src: str, model: str, tid: str | None) -> None:
        is24 = ts >= start_24h
        raw["all_7d"] += tot
        raw["all_24h"] += tot if is24 else 0
        if not tid:
            return
        raw["hit_7d"] += tot
        raw["hit_24h"] += tot if is24 else 0
        cm, ch, tk, mx10, cheap = canonical_model(src, model)
        aw = tot * (mx10 / 10.0)
        is_g62 = "gpt-6.2" in (model or "").lower()
        day_s = datetime.datetime.fromtimestamp(ts / 1000, tz=datetime.timezone.utc).strftime("%Y-%m-%d")
        dd = daily[day_s]
        dd["matched"] += tot
        dd["free"] += tot if cheap else 0
        dd["gpt62"] += tot if is_g62 else 0
        mk = f"{cm}\x1f{ch}\x1f{tk}\x1f{mx10}"
        for st in ((st7[tid], st24[tid]) if is24 else (st7[tid],)):
            st["total"] += tot
            st["free" if cheap else "scarce"] += tot
            st["arkw"] += aw
            st["gpt62"] += tot if is_g62 else 0
            st["calls"] += 1
            st["sum_ctx"] += ctx
            st["over_200k"] += 1 if ctx >= 200_000 else 0
            st["by_model"][mk] += tot
            st["by_model_calls"][mk] += 1

    scan_cands = sorted(
        t3_dir.glob("usage-scan-cache-v*.json"),
        key=lambda p: int(m.group(1)) if (m := re.search(r"-v(\d+)\.json$", p.name)) else 0,
    )
    scan_p = scan_cands[-1] if scan_cands else (t3_dir / "usage-scan-cache-v18.json")
    if scan_p.is_file():
        ver_tag = re.search(r"v\d+", scan_p.name)
        sources.append(f"usage-scan-{ver_tag.group(0) if ver_tag else 'cache'}")
        scan = json.loads(scan_p.read_text("utf-8"))
        mlist, slist = scan.get("models") or [], scan.get("sessions") or []
        for fp, info in (scan.get("files") or {}).items():
            src = "arkDirect" if "ark-direct" in fp else "arkPlan" if "ark-claude" in fp else "ccr" if "ccr-claude" in fp else "claudeAgent" if "astergate" in fp else "cli"
            base = os.path.splitext(os.path.basename(fp))[0]
            for r in info.get("r") or []:
                if not r or not isinstance(r[0], int):
                    continue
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
    return st7, st24, raw, sources, daily


def primary_model_label(by_model: dict[str, int]) -> str:
    return max(by_model.items(), key=lambda x: x[1])[0].split("\x1f", 1)[0] if by_model else "Other"


def build_window(
    label_zh: str, stats: dict, raw_all: int, raw_hit: int, start_ms: int, end_ms: int,
    threads: dict, file_repos: dict, pr_counts: dict[str, int], conn, node: str,
) -> dict:
    cur = conn.cursor() if conn else None
    matched = sum(s["total"] for s in stats.values())
    free_tot, scarce_tot = sum(s["free"] for s in stats.values()), sum(s["scarce"] for s in stats.values())
    arkw_tot = int(round(sum(s["arkw"] for s in stats.values())))
    hit_pct = min(100, int(round(raw_hit * 100 / raw_all))) if raw_all > 0 else 100

    dir_agg = defaultdict(lambda: {"n": 0, "tot": 0, "free": 0, "scarce": 0, "arkw": 0.0, "b2": 0, "models": Counter(), "cases": []})
    mod_agg = defaultdict(lambda: {"n": 0, "calls": 0, "tot": 0, "arkw": 0.0, "dirs": Counter(), "cases": []})
    arch_agg = defaultdict(lambda: {"n": 0, "free": 0, "scarce": 0, "arkw": 0.0, "top": ("", 0)})
    g62_n, g62_raw, g62_arkw, g62_b, g62_cases = 0, 0, 0.0, [0, 0, 0], []
    bench_groups, marathons, bloat_cands = defaultdict(list), [], []

    for tid, s in stats.items():
        repo = infer_repo(tid, threads, file_repos)
        d = classify_dir(tid, repo, threads)
        a = classify_arch(tid, d, s["total"], s["calls"], threads)
        title = threads.get(tid, {}).get("title", tid)[:76]
        pm = primary_model_label(s["by_model"])
        da, aa = dir_agg[d], arch_agg[a]
        da["n"] += 1; da["tot"] += s["total"]; da["free"] += s["free"]; da["scarce"] += s["scarce"]; da["arkw"] += s["arkw"]
        if a == "B2":
            da["b2"] += s["total"]
        da["cases"].append((s["total"], {"title": title, "model": pm, "tokens": s["total"], "calls": s["calls"], "role_tag": a, "detail": ARCH_LABELS.get(a, a)}))
        aa["n"] += 1; aa["free"] += s["free"]; aa["scarce"] += s["scarce"]; aa["arkw"] += s["arkw"]
        if s["total"] > aa["top"][1]:
            aa["top"] = (title, s["total"])
        for mk, mv in s["by_model"].items():
            cm, ch, tk, mx10 = mk.split("\x1f")
            ma = mod_agg[(cm, ch, tk, int(mx10))]
            ma["n"] += 1; ma["calls"] += s["by_model_calls"][mk]; ma["tot"] += mv; ma["arkw"] += mv * (int(mx10) / 10.0)
            ma["dirs"][DIR_LABELS.get(d, d)] += mv
            ma["cases"].append((mv, {"title": title, "model": cm, "tokens": mv, "calls": s["by_model_calls"][mk], "role_tag": DIR_LABELS.get(d, d), "detail": ARCH_LABELS.get(a, a)}))
            da["models"][cm] += mv
        if s["gpt62"] > 0:
            g62_n += 1; g62_raw += s["gpt62"]; g62_arkw += s["gpt62"] * 28.6
            tl = title.lower()
            is_impl_t = any(k in tl for k in ("implement ", "fix #", "fix pr", "fix-pr"))
            if (a in ("C1", "C2") and not is_impl_t) or s["gpt62"] < 3_000_000:
                idx, tag = 0, "轻量复核"
            elif any(k in tl for k in HARD_P0_KEYS):
                idx, tag = 1, "真硬骨头"
            else:
                idx, tag = 2, "常规误用"
            g62_b[idx] += s["gpt62"]
            g62_cases.append((s["gpt62"], {"title": title, "model": "GPT-6.2 Astra (28.6×)", "tokens": s["gpt62"], "calls": s["calls"], "role_tag": tag, "detail": f"{DIR_LABELS.get(d, d)} · Ark 加权 {s['gpt62']*28.6/1e6:.0f}M"}))
        opct = min(100, int(round(s["over_200k"] * 100 / max(1, s["calls"]))))
        if s["total"] >= 120_000_000 and (s["calls"] >= 200 or opct >= 25):
            marathons.append((s["total"], tid, title, DIR_LABELS.get(d, d), pm, s["calls"], int(s["sum_ctx"] / max(1, s["calls"]) / 1000), opct))
        if not is_root_thread(tid) and s["total"] >= 15_000_000 and a not in ("D1", "D2", "E1"):
            bloat_cands.append((s["total"], tid, title, DIR_LABELS.get(d, d), pm, s["calls"]))
        if repo and s["total"] < 300_000_000 and a in ("A1", "A2", "A3", "C1", "C2"):
            bench_groups[(repo, "review" if a in ("C1", "C2") else "coding", pm)].append((tid, s))

    marathon_rows = []
    for tot, tid, title, dlab, pm, calls, avg_k, opct in sorted(marathons, reverse=True)[:8]:
        h_msg = w_sys = runs_w = 0
        if cur:
            for uat, pjs in cur.execute("SELECT updated_at, payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=? AND type='user_message'", (tid,)):
                ums = parse_iso_ms(uat)
                if ums and (ums < start_ms or ums > end_ms):
                    continue
                try:
                    d_u = json.loads(pjs) if pjs else {}
                except Exception:
                    d_u = {}
                txt = str(d_u.get("text") or "")
                cs = str(d_u.get("creationSource") or "")
                is_sys = bool(d_u.get("scheduledTaskId")) or any(txt.startswith(p) for p in ("[T3 Code:", "Delegated task", "Update on pull request", "You have been woken"))
                if is_sys or cs == "mcp":
                    w_sys += 1
                else:
                    h_msg += 1
            for (rat,) in cur.execute("SELECT requested_at FROM orchestration_v2_projection_runs WHERE thread_id=?", (tid,)):
                rms = parse_iso_ms(rat)
                if not rms or (start_ms <= rms <= end_ms):
                    runs_w += 1
        wake_m = max(w_sys, max(0, runs_w - h_msg))
        marathon_rows.append({"title": title, "direction": dlab, "model": pm, "total_tokens": tot, "calls": calls, "avg_ctx_k": avg_k, "pct_over_200k": opct, "human_msgs": h_msg, "wake_msgs": wake_m, "node": node})

    bloat_rows = []
    if cur:
        for tot, tid, title, dlab, pm, calls in sorted(bloat_cands, reverse=True)[:30]:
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
                pat = "shell 读码刷屏" if read_c >= max(15, dups) else "重复轮询命令" if dups >= 10 else "大输出回灌"
                bloat_rows.append({"title": title, "direction": dlab, "model": pm, "total_tokens": tot, "calls": calls, "read_cmds": read_c, "dup_cmds": dups, "stdout_kb": out_kb, "pattern": pat})
            if len(bloat_rows) >= 8:
                break

    bench_rows = []
    for (repo, kind, fam), items in sorted(bench_groups.items(), key=lambda x: -len(x[1])):
        if len(items) < 3 or len(bench_rows) >= 12:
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

    model_rows = []
    for (cm, ch, tk, mx10), mv in sorted(mod_agg.items(), key=lambda x: -x[1]["tot"])[:10]:
        top_d = " · ".join(f"{dn} {int(round(dv*100/max(1,mv['tot'])))}%" for dn, dv in mv["dirs"].most_common(3))
        top_c = [c for _, c in sorted(mv["cases"], key=lambda x: -x[0])[:3]]
        model_rows.append({
            "model": cm, "channel": ch, "tier": {"kind": tk}, "multiplier_x10": mx10,
            "threads": mv["n"], "calls": mv["calls"], "total_tokens": mv["tot"],
            "ark_weighted_tokens": int(round(mv["arkw"])),
            "share_pct": min(100, int(round(mv["tot"] * 100 / max(1, matched)))),
            "ark_share_pct": min(100, int(round(mv["arkw"] * 100 / max(1, arkw_tot)))) if arkw_tot > 0 else 0,
            "top_directions": top_d, "top_cases": top_c,
        })

    dir_rows = []
    for d, v in sorted(dir_agg.items(), key=lambda x: -x[1]["tot"])[:12]:
        prs = int(pr_counts.get(d, 0))
        tpp = int(v["tot"] // prs) if prs > 0 else 0
        fp = int(round(v["free"] * 100 / max(1, v["tot"])))
        if d in ("ops_patrol", "eval_misc"):
            tier = "Overhead"
        elif d == "security_audit":
            tier = "Low" if v["b2"] * 100 >= v["tot"] * 30 else "Overhead"
        elif prs > 0 and tpp <= 35_000_000 and fp >= 45 and (v["arkw"] < arkw_tot * 0.40 or arkw_tot == 0):
            tier = "High"
        elif prs > 0 and tpp <= 120_000_000:
            tier = "Medium"
        else:
            tier = "Low"
        mm = " · ".join(f"{mn.split(' (')[0]} {int(round(mv*100/max(1,v['tot'])))}%" for mn, mv in v["models"].most_common(2))
        top_c = [c for _, c in sorted(v["cases"], key=lambda x: -x[0])[:4]]
        dir_rows.append({
            "id": d, "label": DIR_LABELS.get(d, d), "threads": v["n"], "total_tokens": v["tot"],
            "free_cheap_tokens": v["free"], "scarce_tokens": v["scarce"], "ark_weighted_tokens": int(round(v["arkw"])),
            "merged_prs": prs, "tokens_per_pr": tpp, "roi_tier": {"kind": tier}, "model_mix": mm, "top_cases": top_c,
        })

    p0 = min(100, int(round(g62_b[0] * 100 / g62_raw))) if g62_raw > 0 else 0
    p1 = min(100 - p0, int(round(g62_b[1] * 100 / g62_raw))) if g62_raw > 0 else 0
    p2 = max(0, min(100 - p0 - p1, int(round(g62_b[2] * 100 / g62_raw)))) if g62_raw > 0 else 0
    fp_all = int(round(free_tot * 100 / max(1, matched)))
    tot_prs = sum(pr_counts.values())
    w_alerts = (
        int(p2 >= 25 and g62_raw >= (10_000_000 if label_zh == "24h" else 40_000_000))
        + int(len(marathon_rows) >= (2 if label_zh == "24h" else 4))
        + int(len(bloat_rows) >= 3)
        + int(matched > 0 and (100 - fp_all) >= 38)
    )
    health = {"kind": "Alert", "alerts": w_alerts} if w_alerts >= 2 else {"kind": "Watch", "alerts": w_alerts} if w_alerts == 1 else {"kind": "Healthy"}
    g62_ark_share = int(round(g62_arkw * 100 / max(1, arkw_tot))) if arkw_tot > 0 else 0
    g62_part = (
        f"；GPT-6.2 占 Ark 套餐 {g62_ark_share}%（常规误用 {p2}%）"
        if g62_raw > 0
        else ""
    )
    hot_bits = []
    if marathon_rows:
        hot_bits.append(f"超长会话 {len(marathon_rows)} 项")
    if bloat_rows:
        hot_bits.append(f"工具刷屏 {len(bloat_rows)} 项")
    hot_part = f"；{'、'.join(hot_bits)}" if hot_bits else "；无异常热点"
    summary = f"近 {label_zh} 研发线程消耗 {matched/1e9:.2f}B token，产出 {tot_prs} 次 PR/提交，免费/低倍算力占 {fp_all}%{g62_part}{hot_part}"
    actions = []
    if p2 >= 20 and g62_raw >= 10_000_000:
        actions.append(f"GPT-6.2 常规误用占比 {p2}%（{g62_raw/1e6:.1f}M 原始 = {g62_arkw/1e9:.2f}B Ark 加权），常规功能/小修改走 Ark DS Flash 0.6×")
    if marathon_rows:
        m0 = marathon_rows[0]
        actions.append(f"超长会话「{m0['title'][:36]}」均上下文 {m0['avg_ctx_k']}k（{m0['pct_over_200k']}% ≥200k），按里程碑切新会话")
    if bloat_rows:
        b0 = bloat_rows[0]
        actions.append(f"工具刷屏「{b0['title'][:36]}」含 {b0['read_cmds']} 次 shell 读码 / {b0['dup_cmds']} 次重复命令，改用原生 Read/Edit")
    b2_tok = arch_agg["B2"]["free"] + arch_agg["B2"]["scarce"]
    if matched > 0 and b2_tok * 100 >= matched * 12:
        actions.append(f"多轮全仓复扫 (Deep3+) 占本窗口 {int(round(b2_tok*100/matched))}%（{b2_tok/1e9:.2f}B），单仓封顶 ≤2 轮后切 PR-diff 增量核查")
    if not actions:
        actions.append("当前窗口模型路由与上下文纪律健康，继续保持 DS Flash 0.6× 优先与里程碑换会话")

    return {
        "health": health, "summary": summary, "matched_tokens": matched, "threads_analyzed": len(stats),
        "match_rate_pct": hit_pct, "total_merged_prs": tot_prs, "free_cheap_tokens": free_tot,
        "scarce_tokens": scarce_tot, "ark_weighted_tokens": arkw_tot, "models": model_rows,
        "directions": dir_rows,
        "archetypes": [
            {"code": c, "label": ARCH_LABELS.get(c, c), "threads": v["n"],
             "free_cheap_tokens": v["free"], "scarce_tokens": v["scarce"],
             "ark_weighted_tokens": int(round(v["arkw"])), "top_case": v["top"][0]}
            for c, v in sorted(arch_agg.items(), key=lambda x: -(x[1]["free"] + x[1]["scarce"]))[:14]
        ],
        "marathons": marathon_rows,
        "gpt62": {"total_threads": g62_n, "total_raw_tokens": g62_raw, "total_ark_weighted": int(round(g62_arkw)),
                  "micro_review_pct": p0, "hard_p0_pct": p1, "routine_misuse_pct": p2,
                  "cases": [c for _, c in sorted(g62_cases, key=lambda x: -x[0])[:6]]},
        "model_bench": bench_rows, "tool_bloat": bloat_rows, "actions": actions[:8],
    }


def analyze(t3_dir: pathlib.Path, node: str, now_ms: int | None = None, skip_git: bool = False) -> dict:
    end_ms = now_ms if now_ms is not None else int(time.time() * 1000)
    threads, native, file_repos, conn = load_t3_metadata(t3_dir / "statev2.sqlite")
    pr7, pr24, day_prs = fetch_pr_outputs(end_ms, skip_git=skip_git)
    try:
        st7, st24, raw, srcs, daily = accumulate_usage(t3_dir, native, end_ms - 7 * DAY_MS, end_ms - DAY_MS, end_ms)
        w7 = build_window("7d", st7, raw["all_7d"], raw["hit_7d"], end_ms - 7 * DAY_MS, end_ms, threads, file_repos, pr7, conn, node)
        w24 = build_window("24h", st24, raw["all_24h"], raw["hit_24h"], end_ms - DAY_MS, end_ms, threads, file_repos, pr24, conn, node)
    finally:
        if conn:
            conn.close()
    today_s = datetime.datetime.fromtimestamp(end_ms / 1000, tz=datetime.timezone.utc).strftime("%Y-%m-%d")
    trend = []
    for day_s in sorted(daily.keys())[-14:]:
        dd = daily[day_s]
        is_today = day_s == today_s
        trend.append({
            "day": day_s, "matched_tokens": dd["matched"],
            "free_pct": min(100, int(round(dd["free"] * 100 / max(1, dd["matched"])))),
            "gpt62_raw_tokens": dd["gpt62"],
            "gpt62_misuse_pct": w24["gpt62"]["routine_misuse_pct"] if is_today else w7["gpt62"]["routine_misuse_pct"],
            "marathons": len(w24["marathons"]) if is_today else 0,
            "tool_bloat": len(w24["tool_bloat"]) if is_today else 0,
            "merged_prs": int(day_prs.get(day_s, 0)),
        })
    return {
        "generated_at_ms": end_ms, "analyzer_version": ANALYZER_VERSION,
        "sources": [f"{node}:{s}" for s in (["t3-sqlite"] + srcs)][:24],
        "health": w7["health"], "summary": w7["summary"], "daily_trend": trend,
        "window_7d": w7, "window_24h": w24,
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
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {tok}", "User-Agent": "spawn-cost-roi/2.0"},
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
    ap.add_argument("--skip-git", action="store_true")
    ap.add_argument("--out", default="")
    ap.add_argument("--push", default="")
    args = ap.parse_args()
    snap = analyze(pathlib.Path(args.t3_dir), args.node, args.now_ms, skip_git=args.skip_git)
    payload = json.dumps(snap, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if args.out:
        write_atomic_0600(pathlib.Path(args.out), payload)
    if args.push:
        res = push_snapshot(args.push, payload)
        print(f"cost-roi pushed ok: threads_7d={res.get('threads_7d')} threads_24h={res.get('threads_24h')} history={res.get('history_days')} bytes={len(payload)}")
    elif not args.out:
        sys.stdout.buffer.write(payload + b"\n")
    else:
        print(f"cost-roi wrote {args.out}: threads_7d={snap['window_7d']['threads_analyzed']} bytes={len(payload)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
