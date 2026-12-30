#!/bin/sh
# Contract suite for scripts/web-install.sh and rsi/scenarios/check-web.sh.
set -u
here=$(cd "$(dirname "$0")" && pwd)
helper=$here/web-install.sh
failed=0
ok() { echo "ok   $1"; }
fail() { echo "FAIL $1"; failed=$((failed + 1)); }

pnpm_dir=
if command -v pnpm >/dev/null 2>&1; then pnpm_dir=$(dirname "$(command -v pnpm)")
elif command -v node >/dev/null 2>&1 && [ -x "$(dirname "$(command -v node)")/pnpm" ]; then pnpm_dir=$(dirname "$(command -v node)")
fi
[ -n "$pnpm_dir" ] || { echo "test-web-install: no pnpm on PATH or beside node" >&2; exit 2; }

rm_tree() { python3 -I -c 'import shutil, sys; [shutil.rmtree(p, ignore_errors=True) for p in sys.argv[1:]]' "$@"; }
WORK=$(mktemp -d "${TMPDIR:-/tmp}/test-web-install.XXXXXX") || exit 2
registry_pid=""
trap '[ -z "$registry_pid" ] || kill "$registry_pid" 2>/dev/null || true; rm_tree "$WORK"' EXIT
case $WORK in /*/test-web-install.*) ;; *) echo "test-web-install: bad scratch $WORK" >&2; exit 2 ;; esac
mkdir "$WORK/home" "$WORK/outside" "$WORK/tools" "$WORK/tarballs"
export HOME="$WORK/home" PATH="$pnpm_dir:$PATH"
unset PNPM_HOME XDG_DATA_HOME XDG_CACHE_HOME XDG_STATE_HOME XDG_CONFIG_HOME npm_config_store_dir 2>/dev/null
store=$(cd "$WORK" && env -i PATH="$PATH" HOME="$HOME" pnpm store path 2>/dev/null)
case $store in "$WORK"/*) ;; *) echo "test-web-install: store outside scratch ($store)" >&2; exit 2 ;; esac

cat >"$WORK/stub-pnpm" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >>"$WORK/stub.args"
env | sed 's/=.*//' | grep -vx 'PWD\|OLDPWD\|SHLVL\|_' | sort | tr '\n' ' ' >>"$WORK/stub.env"
echo >>"$WORK/stub.env"
mkdir -p node_modules/.pnpm && cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml
EOF
chmod +x "$WORK/stub-pnpm"

# Fake local npm registry (stopped after lockfile generation)
cat >"$WORK/tools/registry.py" <<'PYEOF'
import base64, hashlib, http.server, json, os, re, sys
root, port_file = sys.argv[1], sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send(self, c, b, k):
        self.send_response(c); self.send_header("Content-Type", k); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        p = self.path.split("?")[0].strip("/")
        m = re.fullmatch(r"([a-z0-9-]+)/-/([a-z0-9.-]+\.tgz)", p)
        if m and os.path.isfile(os.path.join(root, m.group(2))):
            return self.send(200, open(os.path.join(root, m.group(2)), "rb").read(), "application/octet-stream")
        vs = {}
        for f in sorted(os.listdir(root)) if re.fullmatch(r"[a-z0-9-]+", p) else []:
            v = re.fullmatch(re.escape(p) + r"-([0-9]+\.[0-9]+\.[0-9]+)\.tgz", f)
            if not v: continue
            d = open(os.path.join(root, f), "rb").read()
            vs[v.group(1)] = {"name": p, "version": v.group(1), "dist": {
                "tarball": "http://127.0.0.1:%d/%s/-/%s" % (self.server.server_port, p, f),
                "integrity": "sha512-" + base64.b64encode(hashlib.sha512(d).digest()).decode(),
                "shasum": hashlib.sha1(d).hexdigest()}}
        if not vs: return self.send(404, b'{"error":"not found"}', "application/json")
        self.send(200, json.dumps({"name": p, "versions": vs, "dist-tags": {"latest": sorted(vs)[-1]}}).encode(), "application/json")
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(port_file + ".tmp", "w").write(str(s.server_port)); os.rename(port_file + ".tmp", port_file); s.serve_forever()
PYEOF
pack() {
    mkdir -p "$WORK/pkg-$1/package"
    printf '{"name":"%s","version":"1.0.0","main":"index.js"}\n' "$1" >"$WORK/pkg-$1/package/package.json"
    printf 'module.exports = "%s";\n' "$1" >"$WORK/pkg-$1/package/index.js"
    tar -czf "$WORK/tarballs/$1-1.0.0.tgz" -C "$WORK/pkg-$1" package
}
pack made-up-a; pack made-up-b
pnpm_version=$(pnpm --version) || exit 2
mkdir -p "$WORK/pkg-pnpm/package/bin"
printf '{"name":"pnpm","version":"%s","bin":{"pnpm":"bin/pnpm.cjs"}}\n' "$pnpm_version" >"$WORK/pkg-pnpm/package/package.json"
printf '#!/usr/bin/env node\nrequire("fs").writeFileSync("%s", "ran");\n' "$WORK/pnpm-switched" >"$WORK/pkg-pnpm/package/bin/pnpm.cjs"
tar -czf "$WORK/tarballs/pnpm-$pnpm_version.tgz" -C "$WORK/pkg-pnpm" package

python3 -I "$WORK/tools/registry.py" "$WORK/tarballs" "$WORK/registry.port" >"$WORK/registry.log" 2>&1 &
registry_pid=$!
tries=0; until [ -s "$WORK/registry.port" ]; do tries=$((tries + 1)); [ "$tries" -lt 50 ] || exit 2; sleep 0.1; done
printf 'registry=http://127.0.0.1:%s/\n' "$(cat "$WORK/registry.port")" >"$HOME/.npmrc"
lock() {
    rm_tree "$WORK/lockwork" && cp -R "$1" "$WORK/lockwork" &&
        (cd "$WORK/lockwork" && env -i PATH="$PATH" HOME="$HOME" LC_ALL=C pnpm install --lockfile-only --config.manage-package-manager-versions=false --ignore-scripts --ignore-pnpmfile --reporter=silent) >"$WORK/lock.log" 2>&1 &&
        cp "$WORK/lockwork/pnpm-lock.yaml" "$1/" || { cat "$WORK/lock.log"; return 1; }
}
(cd "$WORK" && env -i PATH="$PATH" HOME="$HOME" LC_ALL=C pnpm store add made-up-a@1.0.0 made-up-b@1.0.0) >"$WORK/store.log" 2>&1 || { cat "$WORK/store.log"; exit 2; }

good_web=$WORK/good-web; mkdir -p "$good_web"
cp "$here/../web/pnpm-workspace.yaml" "$good_web/"
printf '{"name":"bb-web","private":true,"version":"0.0.0","type":"module","scripts":{"build":"true"},"dependencies":{"made-up-a":"1.0.0"}}\n' >"$good_web/package.json"
lock "$good_web" || exit 2

mkdir -p "$WORK/host-secret" "$WORK/file-web"
printf '{"name":"secretpkg","version":"1.0.0"}\n' >"$WORK/host-secret/package.json"
printf 'a credential\n' >"$WORK/host-secret/host-secret-marker"
cp "$good_web/pnpm-workspace.yaml" "$WORK/file-web/"
printf '{"name":"bb-web","private":true,"dependencies":{"made-up-a":"1.0.0","secretpkg":"file:%s/host-secret"}}\n' "$WORK" >"$WORK/file-web/package.json"
lock "$WORK/file-web" || exit 2

supply=$WORK/supply; mkdir -p "$supply/apps/api" "$supply/packages/domain"
printf 'packages:\n  - apps/*\n  - packages/*\nnodeLinker: isolated\npackageImportMethod: copy\nengineStrict: true\nallowBuilds:\n  esbuild: false\n' >"$supply/pnpm-workspace.yaml"
printf '{"name":"bb-supply","version":"0.0.0","private":true,"description":"d","type":"module","packageManager":"pnpm@%s","engines":{"node":">=20"},"scripts":{"test":"true"},"devDependencies":{}}\n' "$pnpm_version" >"$supply/package.json"
printf '{"name":"@bb/api","version":"0.0.0","private":true,"description":"d","type":"module","main":"index.js","exports":{".":"./index.js"},"scripts":{"build":"true"},"dependencies":{"made-up-b":"1.0.0","@bb/domain":"workspace:*"},"devDependencies":{}}\n' >"$supply/apps/api/package.json"
printf '{"name":"@bb/domain","version":"0.0.0","private":true,"description":"d","type":"module","exports":{".":"./index.js"},"scripts":{},"dependencies":{"made-up-a":"1.0.0"}}\n' >"$supply/packages/domain/package.json"
lock "$supply" || exit 2
kill "$registry_pid" 2>/dev/null || true; wait "$registry_pid" 2>/dev/null || true; registry_pid=""

copy() { rm_tree "$WORK/$1" && cp -R "$2" "$WORK/$1" && printf '%s' "$WORK/$1"; }
run() {
    if [ "${3-}" = stub ]; then SPAWN_PNPM=$WORK/stub-pnpm sh "$helper" "$1" --offline "--strict=$2" 2>"$WORK/err" >/dev/null
    else sh "$helper" "$1" --offline "--strict=$2" 2>"$WORK/err" >/dev/null; fi
}
own_files() { if find "$1/node_modules" -type f -links +1 | grep -q .; then echo shared; else echo ok; fi; }

# 1. Happy installs (web, real repo web/, stubbed CLI/env, supply copy & hardlink)
tree=$(copy web1 "$good_web")
run "$tree" web && [ -f "$tree/node_modules/made-up-a/index.js" ] && cmp -s "$tree/pnpm-lock.yaml" "$tree/node_modules/.pnpm/lock.yaml" && [ "$(own_files "$tree")" = ok ] \
    && ok "(1) today's web/ installs with own files" || fail "(1) web install: $(tail -n 3 "$WORK/err")"

mkdir -p "$WORK/real-web" && cp "$here/../web/package.json" "$here/../web/pnpm-lock.yaml" "$here/../web/pnpm-workspace.yaml" "$WORK/real-web/"
run "$WORK/real-web" web stub && ok "(1b) repo web/ passes" || fail "(1b) repo web/: $(cat "$WORK/err")"

tree=$(copy web2 "$good_web"); : >"$WORK/stub.args"; : >"$WORK/stub.env"
want="install --frozen-lockfile --prefer-offline --ignore-scripts --ignore-pnpmfile --config.modules-dir=node_modules --config.virtual-store-dir=node_modules/.pnpm --config.manage-package-manager-versions=false --pm-on-fail=ignore --config.package-import-method=clone-or-copy --reporter=append-only"
npm_config_registry=http://127.0.0.1:9/ PNPM_HOME=$WORK/outside npm_config_modules_dir=$WORK/outside \
    SPAWN_PNPM=$WORK/stub-pnpm sh "$helper" "$tree" --prefer-offline --strict=web 2>"$WORK/err" >/dev/null \
    && [ "$(cat "$WORK/stub.args")" = "$want" ] && [ "$(cat "$WORK/stub.env")" = "HOME LC_ALL PATH " ] \
    && ok "(2) pnpm CLI & minimal env pinned" || fail "(2) stub args/env mismatch"

for variant in copy hardlink; do
    tree=$(copy "supply-$variant" "$supply")
    sed -i "s/^packageImportMethod: copy$/packageImportMethod: $variant/" "$tree/pnpm-workspace.yaml"
    run "$tree" supply && [ -f "$tree/apps/api/node_modules/made-up-b/index.js" ] && [ ! -e "$WORK/pnpm-switched" ] \
        && [ "$(readlink -f "$tree/apps/api/node_modules/@bb/domain")" = "$(readlink -f "$tree/packages/domain")" ] \
        && [ "$(own_files "$tree")" = ok ] && [ "$(own_files "$tree/apps/api")" = ok ] \
        && ok "(3) supply ($variant) installs cleanly" || fail "(3) supply ($variant): $(tail -n 3 "$WORK/err")"
done

# 2. Refusal matrix (exit 3, zero pnpm calls, zero markers/outside writes)
refused() {
    : >"$WORK/stub.args"; rm -f "$WORK/marker"
    run "$2" "$3" stub; code=$?
    if [ "$code" -eq 3 ] && grep -qF "$4" "$WORK/err" && [ ! -s "$WORK/stub.args" ] && [ ! -e "$WORK/marker" ] && [ -z "$(ls -A "$WORK/outside")" ]; then
        ok "$1"
    else fail "$1: rc=$code err=$(cat "$WORK/err")"; fi
}
pf="require('fs').writeFileSync('$WORK/marker', 'ran'); module.exports = {};"

t=$(copy bad5 "$good_web"); printf '%s\n' "$pf" >"$t/.pnpmfile.cjs"; refused "(5) .pnpmfile.cjs" "$t" web "has .pnpmfile.cjs"
t=$(copy bad6 "$good_web"); printf '%s\n' "$pf" >"$t/hook.cjs"; printf 'pnpmfile: hook.cjs\n' >>"$t/pnpm-workspace.yaml"; refused "(6) workspace pnpmfile" "$t" web "pnpm-workspace.yaml sets pnpmfile"
t=$(copy bad7 "$good_web"); printf 'modulesDir: %s\n' "$WORK/outside" >>"$t/pnpm-workspace.yaml"; refused "(7) modulesDir outside" "$t" web "pnpm-workspace.yaml sets modulesDir"
t=$(copy bad8-r "$good_web"); ln -s "$t" "$WORK/bad8"; refused "(8) symlink dir" "$WORK/bad8" web "it is not a real directory"
t=$(copy r1 "$good_web"); printf 'registry=http://127.0.0.1:9/\n' >"$t/.npmrc"; refused "(9) .npmrc" "$t" web "has .npmrc"
t=$(copy r2 "$good_web"); rm "$t/pnpm-workspace.yaml"; refused "(10) missing workspace yaml" "$t" web "pnpm-workspace.yaml is not a regular file"
t=$(copy r3 "$good_web"); mv "$t/pnpm-workspace.yaml" "$t/ws.yaml"; ln -s ws.yaml "$t/pnpm-workspace.yaml"; refused "(11) symlink workspace yaml" "$t" web "pnpm-workspace.yaml is not a regular file"
t=$(copy r4 "$good_web"); mv "$t/package.json" "$t/p.json"; ln -s p.json "$t/package.json"; refused "(12) symlink package.json" "$t" web "package.json is not a regular file"
t=$(copy r5 "$good_web"); mkdir "$WORK/out-nm"; ln -s "$WORK/out-nm" "$t/node_modules"; refused "(13) symlink node_modules" "$t" web "node_modules is a symbolic link"; rmdir "$WORK/out-nm"
t=$(copy r6 "$good_web"); printf '{"name":"bb","pnpm":{"overrides":{}}}\n' >"$t/package.json"; refused "(14) package.json pnpm field" "$t" web "package.json has the field pnpm"
t=$(copy r7 "$good_web"); printf '[]\n' >"$t/package.json"; refused "(15) package.json non-object" "$t" web "package.json is not a JSON object"
t=$(copy r8 "$good_web"); printf 'minimumReleaseAgeExclude:\n\t- x\n' >"$t/pnpm-workspace.yaml"; refused "(16) tab indent" "$t" web "indents with a tab"
t=$(copy r9 "$good_web"); printf '  minimumReleaseAgeExclude: []\n' >"$t/pnpm-workspace.yaml"; refused "(17) indented first setting" "$t" web "first setting is indented"
t=$(copy r10 "$good_web"); printf '{modulesDir: x}\n' >"$t/pnpm-workspace.yaml"; refused "(18) flow mapping" "$t" web "not a plain name"
t=$(copy r11 "$good_web"); printf -- '---\n' >"$t/pnpm-workspace.yaml"; refused "(19) non-key line" "$t" web "has a line that is not a key"
refused "(20) supply under web" "$(copy r12 "$supply")" web "pnpm-workspace.yaml sets packages"
refused "(21) web under supply" "$(copy r13 "$good_web")" supply "pnpm-workspace.yaml sets minimumReleaseAgeExclude"
t=$(copy r14 "$supply"); printf 'overrides:\n  made-up-b: 1.0.0\n' >>"$t/pnpm-workspace.yaml"; refused "(22) extra supply key" "$t" supply "pnpm-workspace.yaml sets overrides"
t=$(copy r15 "$supply"); sed -i 's|^  - packages/\*$|  - ../outside|' "$t/pnpm-workspace.yaml"; refused "(23) packages .." "$t" supply "not a plain path inside it"
t=$(copy r16 "$supply"); sed -i "s|^  - packages/\*$|  - $WORK/outside|" "$t/pnpm-workspace.yaml"; refused "(24) packages abs" "$t" supply "not a plain path inside it"
t=$(copy r17 "$supply"); sed -i 's|^packages:$|packages: [apps/*]|' "$t/pnpm-workspace.yaml"; refused "(25) inline packages" "$t" supply "packages is not a block list"
t=$(copy r18 "$supply"); sed -i 's|^  - packages/\*$|  key: value|' "$t/pnpm-workspace.yaml"; refused "(26) non-list packages line" "$t" supply "not a list entry"
t=$(copy r19 "$supply"); mkdir -p "$WORK/out-pkg"; printf '{"name":"x"}\n' >"$WORK/out-pkg/package.json"; ln -s "$WORK/out-pkg" "$t/apps/link"; refused "(27) symlink ws pkg" "$t" supply "apps/link is a symbolic link"; rm_tree "$WORK/out-pkg"
t=$(copy r20 "$supply"); mkdir -p "$WORK/out-apps"; mv "$t/apps" "$WORK/out-apps/apps"; ln -s "$WORK/out-apps/apps" "$t/apps"; refused "(28) symlink ws path" "$t" supply "apps is a symbolic link"; rm_tree "$WORK/out-apps"
t=$(copy r21 "$supply"); printf 'registry=http://127.0.0.1:9/\n' >"$t/apps/api/.npmrc"; refused "(29) ws pkg .npmrc" "$t" supply "apps/api has .npmrc"
t=$(copy r22 "$supply"); printf '{"name":"@bb/api","pnpm":{"overrides":{}}}\n' >"$t/apps/api/package.json"; refused "(30) ws pkg pnpm field" "$t" supply "apps/api/package.json has the field pnpm"
t=$(copy r23 "$supply"); printf '{"name":"bb-supply","pnpm":{"overrides":{}}}\n' >"$t/package.json"; refused "(31) supply root pnpm field" "$t" supply "package.json has the field pnpm"

# F2/F3 lockfile & dependency escapes
refused "(33) file: host dir" "$(copy f1 "$WORK/file-web")" web "not a registry range"
t=$(copy f2 "$good_web"); sed -i "s|\"made-up-a\":\"1.0.0\"|\"made-up-a\":\"link:$WORK/host-secret\"|" "$t/package.json"; refused "(34) link: dep" "$t" web "not a registry range"
t=$(copy f3 "$good_web"); sed -i "s|^        version: 1.0.0$|        version: link:$WORK/host-secret|" "$t/pnpm-lock.yaml"; refused "(35) lockfile link:" "$t" web "not the registry's (version)"
t=$(copy f4 "$good_web"); sed -i "s|^    resolution: {integrity: \(.*\)}$|    resolution: {integrity: \1, tarball: file:$WORK/host-secret}|" "$t/pnpm-lock.yaml"; refused "(36) lockfile tarball:" "$t" web "not a registry integrity alone"
t=$(copy f5 "$good_web"); sed -i 's|"made-up-a":"1.0.0"|"made-up-a":"workspace:*"|' "$t/package.json"; refused "(37) workspace:* in web" "$t" web "not a registry range"
t=$(copy f6 "$supply"); sed -i "s|link:../../packages/domain|link:$WORK/host-secret|" "$t/pnpm-lock.yaml"; refused "(38) supply abs link" "$t" supply "by an absolute path"
t=$(copy f7 "$supply"); sed -i 's|link:../../packages/domain|link:../../../host-secret|' "$t/pnpm-lock.yaml"; refused "(39) supply .. link" "$t" supply "links a directory outside it"
t=$(copy f8 "$supply"); ln -s "$WORK/host-secret" "$t/inside-link"; sed -i 's|link:../../packages/domain|link:../../inside-link|' "$t/pnpm-lock.yaml"; refused "(40) supply symlink escape" "$t" supply "links a directory outside it"
t=$(copy f9 "$supply"); sed -i 's|"@bb/domain":"workspace:\*"|"@bb/domain":"workspace:^"|' "$t/apps/api/package.json"; refused "(41) workspace:^" "$t" supply "not a registry range"
t=$(copy f10 "$supply"); sed -i 's|^packages:$|packages:\n  x@link:../outside:\n    resolution: {integrity: sha512-x}|' "$t/pnpm-lock.yaml"; refused "(42) pkg key link:" "$t" supply "not the registry's"
t=$(copy l2 "$good_web"); sed -i 's|^packages:$|packages:\n  ? x@1.0.0\n  : {resolution: {tarball: x}}|' "$t/pnpm-lock.yaml"; refused "(44) complex key" "$t" web "complex key"
t=$(copy e1 "$good_web"); sed -i "s|^        version: 1.0.0$|        version: \"\\\\x6cink:$WORK/host-secret\"|" "$t/pnpm-lock.yaml"; refused "(50) escaped value" "$t" web "a backslash or a double quote"
t=$(copy e2 "$good_web"); sed -i "s|^packages:$|packages:\\n  \"secretpkg@\\\\x66ile:$WORK/host-secret\":\\n    resolution: {integrity: sha512-x}|" "$t/pnpm-lock.yaml"; refused "(51) escaped pkg key" "$t" web "a backslash or a double quote"
t=$(copy e3 "$good_web"); sed -i "s|^    resolution: {integrity: \(.*\)}$|    \"r\\\\x65solution\": {directory: $WORK/host-secret, type: directory}|" "$t/pnpm-lock.yaml"; refused "(52) escaped resolution" "$t" web "a backslash or a double quote"
t=$(copy e4 "$supply"); sed -i 's|^        version: link:../../packages/domain$|        version: "link:../../packages/domain"|' "$t/pnpm-lock.yaml"; refused "(53) double quote supply" "$t" supply "a backslash or a double quote"
t=$(copy e5 "$supply"); sed -i "s|^        version: link:../../packages/domain$|        version: \"\\\\x6cink:$WORK/host-secret\"|" "$t/pnpm-lock.yaml"; refused "(54) escaped value supply" "$t" supply "a backslash or a double quote"

[ -z "$(find "$WORK" -path '*/node_modules/*' \( -name host-secret-marker -o -lname "$WORK/host-secret*" \) -print -quit)" ] \
    && ok "no host-secret leaked into any node_modules" || fail "host-secret leaked"

# (43) post-install lockfile mismatch & usage (exit 2)
sed 's|cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml|printf other >node_modules/.pnpm/lock.yaml|' "$WORK/stub-pnpm" >"$WORK/stub-other-lock"
chmod +x "$WORK/stub-other-lock"; t=$(copy l1 "$good_web")
SPAWN_PNPM=$WORK/stub-other-lock sh "$helper" "$t" --offline --strict=web 2>"$WORK/err" >/dev/null
[ "$?" -eq 1 ] && grep -qF "is not $t/pnpm-lock.yaml after the install" "$WORK/err" && ok "(43) mismatched lock.yaml fails" || fail "(43) lock mismatch"

for args in "--offline" "--offline --strict=none" "--online --strict=web" "--offline --strict="; do
    # shellcheck disable=SC2086
    SPAWN_PNPM=$WORK/stub-pnpm sh "$helper" "$good_web" $args >/dev/null 2>&1
    [ "$?" -eq 2 ] && ok "(32) usage [$args] -> 2" || fail "(32) usage [$args]"
done

# 3. check-web.sh reviewed-set checks (45)-(49)
mkdir -p "$WORK/cw-ctl/rsi/scenarios" "$WORK/cw-base/web"
cp "$here/../rsi/scenarios/check-web.sh" "$WORK/cw-ctl/rsi/scenarios/"
cp "$good_web/package.json" "$good_web/pnpm-lock.yaml" "$good_web/pnpm-workspace.yaml" "$WORK/cw-base/web/"
cw() {
    printf '%s\n# test\n' "$3" >"$WORK/cw-ctl/rsi/scenarios/web-dependencies-reviewed"
    (cd "$2" && SPAWN_BASELINE_TREE=$WORK/cw-base sh "$WORK/cw-ctl/rsi/scenarios/check-web.sh") >"$WORK/cw.out" 2>&1
    grep -qF "$4" "$WORK/cw.out" && ok "$1" || fail "$1: got [$(head -n 3 "$WORK/cw.out" | tr '\n' ' ')]"
}
cw_t() { rm_tree "$WORK/$1" && mkdir -p "$WORK/$1/web" && cp "$good_web/package.json" "$good_web/pnpm-lock.yaml" "$good_web/pnpm-workspace.yaml" "$WORK/$1/web/" && printf '%s' "$WORK/$1"; }
cw "(45) base set passes" "$(cw_t cw1)" none "no node_modules in"
t=$(cw_t cw2); printf 'minimumReleaseAgeExclude:\n  - made-up-a@1.0.0\n' >"$t/web/pnpm-workspace.yaml"; cw "(46) changed workspace yaml" "$t" none "web dependencies changed (web/pnpm-workspace.yaml)"
t=$(cw_t cw3); printf 'registry=http://127.0.0.1:9/\n' >"$t/web/.npmrc"; cw "(47) new .npmrc" "$t" none "web dependencies changed (web/.npmrc)"
t=$(cw_t cw4); printf 'minimumReleaseAgeExclude:\n  - made-up-a@1.0.0\n' >"$t/web/pnpm-workspace.yaml"
rev=$({ cat "$t/web/package.json" "$t/web/pnpm-lock.yaml"; printf '== web/pnpm-workspace.yaml\n'; cat "$t/web/pnpm-workspace.yaml"; } | sha256sum | cut -d' ' -f1)
cw "(48) reviewed set passes" "$t" "$rev" "web dependencies: the owner reviewed this set"
printf 'registry=http://127.0.0.1:9/\n' >"$t/web/.npmrc"
cw "(49) reviewed + .npmrc refused" "$t" "$rev" "web dependencies changed (web/"

# 4. check-web.sh candidate failure exit-code normalization (50)-(51)
mkdir -p "$WORK/cw-ctl/web/node_modules" "$WORK/cw-bin"
cat >"$WORK/cw-bin/node" <<'EOF'
#!/bin/sh
exit "${CW_NODE_RC:-0}"
EOF
cat >"$WORK/cw-bin/npm" <<'EOF'
#!/bin/sh
exit "${CW_NPM_RC:-0}"
EOF
chmod +x "$WORK/cw-bin/node" "$WORK/cw-bin/npm"
t=$(cw_t cw5)
rc=0
(cd "$t" && PATH="$WORK/cw-bin:$PATH" CW_NODE_RC=0 CW_NPM_RC=2 SPAWN_BASELINE_TREE=$WORK/cw-base sh "$WORK/cw-ctl/rsi/scenarios/check-web.sh") >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 1 ] && ok "(50) tsc/npm exit 2 normalized to candidate failure exit 1" || fail "(50) expected exit 1 on npm exit 2, got $rc"
rc=0
(cd "$t" && PATH="$WORK/cw-bin:$PATH" CW_NODE_RC=2 CW_NPM_RC=0 SPAWN_BASELINE_TREE=$WORK/cw-base sh "$WORK/cw-ctl/rsi/scenarios/check-web.sh") >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 1 ] && ok "(51) node --test exit 2 normalized to candidate failure exit 1" || fail "(51) expected exit 1 on node exit 2, got $rc"

[ "$failed" -eq 0 ] && echo "test-web-install: all passed" || echo "test-web-install: $failed FAIL"
[ "$failed" -eq 0 ]
