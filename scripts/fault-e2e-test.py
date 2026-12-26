#!/usr/bin/env python3
"""One real node/gateway/PG17 stack per fault. See docs/ops.md."""
import argparse
import base64
import concurrent.futures
from contextlib import closing
import hashlib
import http.client
import http.server
import io
import json
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess as sp
import sys
import tarfile
import tempfile
import threading
import time

FAULTS = ("node", "pending", "ack", "stale", "duplicate", "gateway", "pg", "partition", "upgrade")
ROOT = Path("/data01/r5-fault")
JOB = "gate-0123456789ab-fault001"
HOST = "127.0.0.1"
GATEWAY = (HOST, 18301)
DB = "@%2Fdev%2Fshm:18302/postgres"
PGDATA = "/dev/shm/pgdata"
GATE = b"""set -eu
echo running
while [ ! -f /sync/go ]; do sleep 0.05; done
echo fault-ok
echo '{"v":1,"verdict":"accepted"}' > "$SPAWN_GATE_VERDICT"
"""


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait(predicate, what, timeout=15):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    raise TimeoutError(what)


def run(*args, **kwargs):
    return sp.check_output(args, timeout=20, **kwargs).decode().strip()


def sql(query):
    return run("psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-h", "/dev/shm",
               "-p", "18302", "-U", "owner", "postgres", input=query.encode())


def pg_start():
    run("pg_ctl", "-D", PGDATA, "-l", "/work/pg.log", "-w", "start", "-o",
        "-k /dev/shm -h '' -p 18302 -c jit=off -c shared_buffers=16MB")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def artifact(role, data):
    digest = sha(data)
    path = Path("artifacts/sha256") / digest[:2] / digest
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return dict(role=role, digest="sha256:" + digest, size=len(data),
                url="/node/v1/artifacts/sha256:" + digest)


def enqueue():
    # Same baseline, delta and controller layout as spawn-node daemon_test.grantFor.
    run("git", "init", "-q")
    commits, urls = [], []
    for ref, role in [("base", "baseline_bundle"), ("candidate", "delta_bundle")]:
        run("git", "-c", "user.name=fault", "-c", "user.email=fault@localhost",
            "commit", "-qm", ref, "--allow-empty")
        commits.append(run("git", "rev-parse", "HEAD"))
        run("git", "branch", ref)
        run("git", "bundle", "create", role, ref if ref == "base" else "base..candidate")
        urls.append(artifact(role, Path(role).read_bytes()))
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.USTAR_FORMAT) as pack:
        for name, data in [("scripts/rsi/gate.sh", GATE), ("rsi/scenarios/test", b"ok")]:
            entry = tarfile.TarInfo(name)
            entry.mode, entry.size = 0o755, len(data)
            pack.addfile(entry, io.BytesIO(data))
    urls.append(artifact("controller_pack", buf.getvalue()))
    inputs = dict(repo="spawn", base=commits[0], candidate=commits[1], controller="c" * 40,
                  scenarios_sha256=sha((sha(b"ok") + "  test\n").encode()), scenario=None)
    job = dict(job_id=JOB, kind="gate", base_commit=commits[0], queue_wait_ms=90000,
               cost=dict(gate_sandbox=1, tmpfs_mb=16384),
               spec=dict(inputs=inputs, timeout_s=60, artifact_urls=urls))
    sql("select spawn_remote_job_enqueue('" + json.dumps(job) + "')")


def forward(request):
    with closing(http.client.HTTPConnection(*GATEWAY, timeout=10)) as conn:
        conn.request(*request)
        res = conn.getresponse()
        return res.status, res.getheaders(), res.read()


class Proxy(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        p = self.server
        if self.headers.get("Upgrade"):
            return  # no PTYs in this test
        request = (self.command, self.path, self.rfile.read(int(self.headers.get("Content-Length", 0))),
                   dict(self.headers))
        result = self.path.endswith("/result")
        beat = self.path.endswith("/heartbeat")
        if result:
            p.uploads.append(request)
        if p.block:
            return
        # Prevent the heartbeat's alternate ACK path masking a lost POST response.
        if (beat and p.fault == "ack" and len(p.accepted) < 2
                and json.loads(request[2]).get("lease_results_pending")):
            return
        try:
            status, headers, body = forward(request)
            if result and status == 503:
                p.busy = True
            if status == 200 and result:
                if not p.accepted and p.fault in ("ack", "duplicate"):
                    p.version = sql("select xmin from spawn_remote_jobs")
                p.accepted.append(request)
                if p.fault == "ack" and len(p.accepted) == 1:
                    return
            if beat and status == 200:
                p.beats.append((self.headers["Spawn-Node-Id"], json.loads(body)))
            self.send_response_only(status)
            for key, value in headers:
                self.send_header(key, value)
            self.end_headers()
            self.wfile.write(body)
        except (OSError, http.client.HTTPException):
            if result:
                p.disconnected = True

    do_POST = do_GET


def gateway():
    proc = sp.Popen(["spawn-node-gateway"], env=dict(os.environ,
        SPAWN_NODE_GATEWAY_LISTEN="%s:%d" % GATEWAY, SPAWN_NODE_GATEWAY_WORKERS="4",
        SPAWN_NODE_GATEWAY_DATABASE_URL="postgres://spawn_node_gateway_postgres" + DB,
        SPAWN_NODE_GATEWAY_KEY_FILE="/work/primary", SPAWN_NODE_ARTIFACTS="/work/artifacts",
        SPAWN_NODE_RESULTS="/work/spool"))

    def listening():
        check(proc.poll() is None, "gateway exited")
        try:
            with socket.create_connection(GATEWAY, timeout=1):
                return True
        except OSError:
            return False
    wait(listening, "gateway startup")
    return proc


def enroll(name, url, owner):
    # ring-generated Ed25519 PKCS#8 v2 ends in the raw 32-byte public key.
    pub = base64.urlsafe_b64encode(Path("primary").read_bytes()[-32:]).decode().rstrip("=")
    token = run("spawn", "node", "enroll-token", name, "--primary-pubkey", pub, env=owner)
    spec = dict(v=1, name=name, cell_id="c0", labels=["linux", "amd64"],
                resources_total=dict(cores=4, mem_mb=16384, disk_mb=65536),
                capacities_total=dict(gate_sandbox=1), tmpfs_budget_mb=16384, holds={})
    Path("spec").write_text(json.dumps(spec))
    run("/tools/node", "enroll", "--root", "/work/" + name, "--gateway", url, "--name",
        name, "--spec-file", "spec", "--token-file", "-", input=token.encode())


def launch(url, name="worker"):
    return sp.Popen(["./spawn-node", "run", "--root", "/work/" + name, "--gateway", url,
                     "--config", "/work/config"], env=dict(os.environ, SPAWN_NODE_AUTO_UPGRADE="on"))


def kill(proc):
    proc.kill()
    check(proc.wait(timeout=5) == -signal.SIGKILL, "process exited before SIGKILL")


def replay(request, status):
    code, _, data = forward(request)
    check(code == status and (code == 200 or json.loads(data)["error"] == "lease_fenced"),
          "unexpected replay response %d" % code)


def verify(proxy):
    wait(lambda: proxy.accepted, "missing successful result POST", 25)
    line, log = proxy.accepted[-1][2].split(b"\n", 1)
    meta = json.loads(line)
    epoch = meta["lease_epoch"]
    folder = JOB + "." + str(epoch)
    node = Path("worker/results") / folder
    wait(lambda: (node / ".acked").exists(), "result still pending on node")
    ack = dict(job_id=JOB, lease_epoch=epoch)
    check(any(ack in beat.get("acked_results", []) for _, beat in proxy.beats), "no heartbeat ACK")
    check(log == b"running\nfault-ok\n" and meta["exit_code"] == 0 and
          json.loads(meta["verdict_raw"])["verdict"] == "accepted", "unexpected script outcome")
    for directory in [node, Path("spool") / folder]:
        check((directory / "log").read_bytes() == log and
              (directory / "meta.json").read_bytes().rstrip(b"\n") == line, "disk != POST")
    if proxy.fault in ("ack", "duplicate"):
        check(sql("select xmin from spawn_remote_jobs") == proxy.version, "duplicate result rewrote PG")
    if proxy.fault == "pg":
        # Lose the database process again *after* ACK. Require recovery from WAL.
        run("pg_ctl", "-D", PGDATA, "-m", "immediate", "-w", "stop")
        pg_start()
    row = sql("select state,lease_epoch,exit_code,result_sha256,log_sha256 from spawn_remote_jobs")
    check(row == "completed|%d|0|%s|%s" % (epoch, sha(line), sha(log)), "PG != POST")
    events = sql("""select kind #>> '{detail,record,job_id}',kind #>> '{detail,record,lease_epoch}',
        kind #>> '{detail,record,result_sha256}' from spawn_events where event_name='node.recorded'
        and kind #>> '{detail,record,type}'='remote_job.completed'""")
    check(events == "%s|%d|%s" % (JOB, epoch, sha(line)), "missing/duplicate completion")
    check(all(r[2] == line + b"\n" + log for r in proxy.accepted), "divergent ACKs")
    return dict(epoch=epoch, uploads=len(proxy.uploads), result_sha256=sha(line))


def rollback(proxy, url, owner):
    binary = Path("spawn-node")
    original = sha(binary.read_bytes())
    asset = "spawn-node-linux-amd64"
    trial = Path("/tools/trial").read_bytes()
    Path(asset).write_bytes(trial)
    Path("SHA256SUMS").write_text(sha(trial) + "  " + asset + "\n")
    run("spawn", "node", "release", "v1-bad", "--dir", "/work", "--build-sha", "badc0de",
        env=dict(owner, SPAWN_NODE_ARTIFACTS="/work/artifacts"))
    seq = int(sql("select seq from spawn_node_release"))
    marker = Path("spawn-node.trial")
    check(launch(url).wait(timeout=20) == 0 and binary.read_bytes() == trial, "trial not installed")
    # Simulate the service manager, crashing the trial before its first successful beat.
    proxy.block = True
    for start in range(1, 4):
        proc = launch(url)
        wait(lambda: json.loads(marker.read_text()).get("starts") == start, "trial startup")
        kill(proc)
    check(launch(url).wait(timeout=5) != 0 and sha(binary.read_bytes()) == original,
          "previous binary not restored")
    check(json.loads(marker.read_text()) == dict(seq=seq, rolled_back="badc0de", reason="crash_loop"),
          "rollback not durable")
    proxy.block = False
    proc = launch(url)
    wait(lambda: sql("select rolled_back and offer_node_id is null from spawn_node_release") == "t",
         "release not halted")
    kill(proc)
    # Restart without the local marker: only the release-level halt can protect a fresh peer.
    marker.rename("rollback-proof")
    start = len(proxy.beats)
    proc = launch(url)
    wait(lambda: sql("select beat->'upgrade' is null from spawn_node_state") == "t",
         "rollback state still present on worker")
    enroll("peer", url, owner)
    peer = launch(url, "peer")
    peer_id = sql("select node_id from spawn_node_state where name='peer'")
    wait(lambda: any(n == peer_id for n, _ in proxy.beats[start:]), "no peer beat")
    check(sql("select spawn_node_platform(spec->'labels') from spawn_node_state where name='peer'")
          == "linux/amd64" and not any(b.get("release") for _, b in proxy.beats[start:]),
          "bad release offered again")
    kill(peer)
    kill(proc)


def inject(fault, node, gw, proxy, url):
    go = Path("/sync/go")
    initial = int(sql("select lease_epoch from spawn_remote_jobs where state='leased'"))
    if fault == "node":
        kill(node)
        node = launch(url)
    elif fault == "gateway":
        kill(gw)
    elif fault == "pg":
        run("pg_ctl", "-D", PGDATA, "-m", "fast", "-w", "stop")
    elif fault in ("partition", "pending", "stale"):
        proxy.block = True
    go.touch()
    wait(lambda: proxy.uploads, "no POST during injection")
    if fault == "gateway":
        wait(lambda: proxy.disconnected, "no failed POST to dead gateway")
        gateway()
    elif fault == "pg":
        wait(lambda: proxy.busy, "gateway did not see PG outage")
        pg_start()
    elif fault == "partition":
        time.sleep(2)
        proxy.block = False
    elif fault == "pending":
        kill(node)
        proxy.block = False
        launch(url)
    elif fault == "stale":
        node.send_signal(signal.SIGSTOP)
        time.sleep(15.2)
        sql("select spawn_node_sweep()")
        check(sql("select state from spawn_remote_jobs") == "result_pending", "missing grace")
        time.sleep(5.2)
        check(sql("select grace_until_ms < spawn_now_ms() from spawn_remote_jobs") == "t",
              "grace has not elapsed")
        node.send_signal(signal.SIGCONT)
        replay(proxy.uploads[0], 409)  # Still the same epoch, between sweeps.
        sql("select spawn_node_sweep()")
        check(sql("select state from spawn_remote_jobs") == "queued", "missing fence")
        replay(proxy.uploads[0], 409)  # Epoch has advanced.
        proxy.block = False
        check(not (Path("spool") / (JOB + "." + str(initial))).exists(), "stale write")
    elif fault == "duplicate":
        request = wait(lambda: proxy.accepted, "missing first ACK")[0]
        replay(request, 200)
    elif fault == "ack":
        wait(lambda: len(proxy.accepted) >= 2, "missing retransmission")
    proof = verify(proxy)
    if fault in ("gateway", "partition", "pg", "pending", "ack"):
        check(len(proxy.uploads) > 1 and proxy.uploads[0][2] == proxy.accepted[-1][2],
              "retransmission missing or changed result")
    if fault == "pending":
        check(proxy.uploads[0][3]["Spawn-Node-Boot"] != proxy.accepted[-1][3]["Spawn-Node-Boot"],
              "pending result not recovered on new boot")
    expected = initial + 2 if fault in ("node", "stale") else initial
    check(proof["epoch"] == expected, "unexpected lease epoch")
    if fault == "upgrade":
        check(sql("select rolled_back and offer_node_id is null from spawn_node_release") == "t",
              "lost rollback halt after recovery")
    return proof


def exercise(fault):
    os.umask(0o077)
    check(run("postgres", "--version").startswith("postgres (PostgreSQL) 17."), "need PG17")
    run("initdb", "-D", PGDATA, "-U", "owner", "-A", "trust", "-E", "UTF8", "--no-locale")
    pg_start()
    owner = dict(os.environ, SPAWN_DATABASE_URL="postgres://owner:" + secrets.token_hex(24) + DB)
    run("spawn", "init-db", env=owner)
    Path("artifacts").mkdir()
    gw = gateway()
    proxy = http.server.ThreadingHTTPServer((HOST, 0), Proxy)
    proxy.fault, proxy.block = fault, False
    proxy.uploads, proxy.accepted, proxy.beats = [], [], []
    proxy.busy = proxy.disconnected = False
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    url = "http://%s:%d" % proxy.server_address
    shutil.copy("/tools/node", "spawn-node")
    Path("config").write_text(json.dumps(dict(sandbox="namespace", gate_path=os.environ["PATH"],
        gate_pg_bin="/pg/bin", herdr_socket="/work/absent/herdr.sock",
        keep_agent_socket="/work/absent/keep.sock", raw_archive=dict(disabled=True))))
    enroll("worker", url, owner)
    if fault == "upgrade":
        rollback(proxy, url, owner)
    if fault == "stale":
        sql("select spawn_node_set_failover_policy(10000,15000,5000)")
    enqueue()
    node = launch(url)
    wait(lambda: any(p.read_bytes() == b"running\n"
                     for p in Path("worker/results").glob("*/stdout.head")), "gate did not start")
    return inject(fault, node, gw, proxy, url)


def worker(fault):
    # Only structured evidence crosses the namespace. Never copy child stderr into reports.
    try:
        result = dict(ok=True, **exercise(fault))
    except (RuntimeError, TimeoutError) as error:
        result = dict(ok=False, error=str(error))
    except sp.CalledProcessError as error:
        result = dict(ok=False, error="%s exited %d" % (error.cmd[0], error.returncode))
    except Exception as error:
        result = dict(ok=False, error=type(error).__name__)
    print(json.dumps(result), flush=True)


def clean(path):
    # Controller caches may be read-only. Never follow symlinks.
    for _, _, _, fd in os.fwalk(path, follow_symlinks=False):
        os.fchmod(fd, 0o700)
    shutil.rmtree(path)


def isolated(fault, iteration, tools):
    start = time.monotonic()
    work = tempfile.mkdtemp(dir=ROOT)
    try:
        args = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session",
                "--proc", "/proc", "--dev", "/dev", "--dir", "/data01/tmp", "--dir", "/sync",
                "--bind", work, "/work", "--chdir", "/work", "--clearenv",
                "--setenv", "LD_LIBRARY_PATH", "/pg/lib", "--setenv", "HOME", "/work",
                "--setenv", "TMPDIR", "/data01/tmp",
                "--setenv", "PATH", "/tools:/pg/bin:/usr/bin:/bin", "--setenv", "GOMAXPROCS", "2"]
        for path in ["/usr", "/bin", "/lib", "/lib64", "/etc/passwd"]:
            args += ["--ro-bind", path, path]
        for name, src in tools.items():
            args += ["--ro-bind", str(src), "/" + name]
        args += ["/usr/bin/python3", "-I", "-c",
                 "import runpy,sys; runpy.run_path('/test.py')['worker'](sys.argv[1])", fault]
        data = sp.check_output(args, timeout=90, stderr=sp.DEVNULL)
        result = json.loads(data)
    except sp.TimeoutExpired:
        result = dict(ok=False, error="90s deadline")
    except (sp.CalledProcessError, ValueError, OSError) as error:
        result = dict(ok=False, error="isolated worker: " + type(error).__name__)
    finally:
        clean(work)
    return dict(fault=fault, iteration=iteration, seconds=round(time.monotonic() - start, 3), **result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fault", choices=FAULTS, action="append")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--node-src", type=Path, default=ROOT / "spawn-node")
    args = parser.parse_args()
    check(args.repeat > 0 and args.jobs > 0, "need positive repeat/jobs")
    check(sys.platform == "linux" and os.geteuid() != 0, "requires non-root Linux")
    start = time.monotonic()
    faults = list(dict.fromkeys(args.fault or FAULTS))
    os.environ["TMPDIR"] = "/data01/tmp"
    ROOT.mkdir(mode=0o700, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT) as build:
        tools = {"test.py": Path(__file__).resolve(),
                 "pg": Path(shutil.which("postgres")).resolve().parents[1]}
        for tool in ("bwrap", "cargo", "rustc"):
            tools["tools/" + tool] = Path(shutil.which(tool)).resolve()
        for tool in ("spawn", "spawn-node-gateway"):
            tools["tools/" + tool] = Path(os.environ["CARGO_TARGET_DIR"]) / "debug" / tool
        for name in (["node", "trial"] if "upgrade" in faults else ["node"]):
            binary = Path(build) / name
            flags = []
            if name == "trial":
                flags = ["-ldflags=-X github.com/thinkseek/spawn-node/internal/buildinfo.BuildSHA=badc0de"]
            sp.run(["go", "build", *flags, "-o", binary, "./cmd/spawn-node"], cwd=args.node_src,
                   check=True, env=dict(os.environ, CGO_ENABLED="0", GOCACHE=str(ROOT / "go-cache")))
            tools["tools/" + name] = binary
        with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
            futures = [pool.submit(isolated, fault, i + 1, tools)
                       for i in range(args.repeat) for fault in faults]
            runs = [future.result() for future in concurrent.futures.as_completed(futures)]
    passed = {f: sum(r["ok"] for r in runs if r["fault"] == f) for f in faults}
    print(json.dumps(dict(repeat=args.repeat, jobs=args.jobs, passed=passed,
                          seconds=round(time.monotonic() - start, 3), runs=runs)))
    return 0 if all(r["ok"] for r in runs) else 1


if __name__ == "__main__":
    sys.exit(main())
