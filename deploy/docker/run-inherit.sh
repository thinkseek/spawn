#!/usr/bin/env bash
# Launch Spawn in Docker while inheriting verified secret-free host toolchains read-only.
set -euo pipefail

usage() {
    echo "usage: deploy/docker/run-inherit.sh --data-dir <dir> [--config <file>] [--repo <dir>] [--image <image>] [--dry-run] [-- <spawn args...>]"
}

DATA_DIR="" CONFIG_FILE="" REPO_DIR="" IMAGE="spawn:latest" DRY_RUN=0
SPAWN_ARGS=()

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1; shift ;;
        --data-dir | --config | --repo | --image)
            [ "$#" -ge 2 ] || { echo "error: $1 requires a value" >&2; exit 2; }
            case "$1" in
                --data-dir) DATA_DIR=$2 ;;
                --config) CONFIG_FILE=$2 ;;
                --repo) REPO_DIR=$2 ;;
                --image) IMAGE=$2 ;;
            esac
            shift 2
            ;;
        -h | --help) usage; exit 0 ;;
        --) shift; SPAWN_ARGS=("$@"); break ;;
        *) echo "error: unknown flag: $1" >&2; usage >&2; exit 2 ;;
    esac
done

[ -n "$DATA_DIR" ] || { echo "error: --data-dir is required" >&2; usage >&2; exit 2; }

HOST_HOME="${HOME:-}"
CONTAINER_HOME="/home/spawn"

config_is_safe() {
    python3 -I - "$1" "$2" <<'PY'
import re, sys
from urllib.parse import unquote, urlsplit

URL_RE = re.compile(r"(?:[A-Za-z][A-Za-z0-9+.-]*:)?//[^\s\"'<>`)\\]+")
BAD_TERMS = ("token", "credential-provider", "credential_provider")
SECRET_KEYS = ("password", "token", "secret", "apikey", "api_key")
GIT_LEAKS = ("extraheader", "authorization:", "bearer ", "ghp_", "github_pat_", "sk-ant-", "sk-proj-")
TRIPLE_DQ, TRIPLE_SQ = '"' * 3, "'" * 3

def has_userinfo_url(text: str) -> bool:
    for m in URL_RE.finditer(text):
        raw = m.group(0)
        candidate = raw if "://" in raw else "https:" + raw
        try:
            parts = urlsplit(candidate)
        except ValueError:
            return True
        if parts.username is not None or parts.password is not None:
            return True
        if "@" in parts.netloc or "@" in unquote(parts.netloc):
            return True
    return False

def join_continuations(text: str) -> list[str]:
    out, cur, continuing = [], "", False
    for raw in text.splitlines():
        if not continuing and raw.lstrip().startswith(("#", ";")):
            out.append(raw); continue
        cur = (cur + raw) if continuing else raw
        if (len(raw) - len(raw.rstrip("\\"))) % 2 == 1:
            cur, continuing = cur[:-1], True
            continue
        out.append(cur)
        cur, continuing = "", False
    if continuing:
        out.append(cur)
    return out

def normalize_git_value(value: str) -> str | None:
    out, q, i, esc = [], False, 0, {'"': '"', "\\": "\\", "n": "\n", "t": "\t", "b": "\b"}
    while i < len(value):
        ch = value[i]
        if ch == '"': q = not q; i += 1
        elif q and ch == "\\":
            if i + 1 >= len(value) or value[i + 1] not in esc: return None
            out.append(esc[value[i + 1]]); i += 2
        else: out.append(ch); i += 1
    return None if q else "".join(out)

def gitconfig_is_safe(text: str) -> bool:
    for raw in join_continuations(text):
        line = raw.strip()
        if not line or line[0] in "#;":
            continue
        norm = normalize_git_value(line)
        if norm is None or re.match(r"\[\s*include(?:if)?\b", line, re.IGNORECASE):
            return False
        low = norm.lower()
        if any(k in low for k in GIT_LEAKS) or has_userinfo_url(low):
            return False
        if "=" in norm:
            k, v = [p.strip().lower() for p in norm.split("=", 1)]
            if k.startswith(("include.", "includeif.")) or any(w in k for w in SECRET_KEYS):
                return False
            if (k == "helper" or k.endswith(".helper")) and v.startswith("!"):
                return False
    return True

def cargoconfig_is_safe(text: str) -> bool:
    def bad_key(key: str) -> bool:
        return any(t in key.lower() for t in BAD_TERMS)

    def walk(node) -> bool:
        if isinstance(node, dict):
            return all(not bad_key(str(k)) and walk(v) for k, v in node.items())
        if isinstance(node, list):
            return all(walk(v) for v in node)
        if isinstance(node, str):
            low = node.lower()
            return not any(t in low for t in BAD_TERMS) and not has_userinfo_url(node)
        return True

    try:
        import tomllib
    except ModuleNotFoundError:
        tomllib = None
    if tomllib is None:
        if "\\" in text or TRIPLE_DQ in text or TRIPLE_SQ in text:
            return False
        for raw in text.splitlines():
            line = raw.strip()
            if not line or line[0] in "#;":
                continue
            low = line.lower()
            if any(t in low for t in BAD_TERMS) or has_userinfo_url(line):
                return False
        return True
    try:
        data = tomllib.loads(text)
    except Exception:
        return False
    return walk(data)

try:
    text = open(sys.argv[1], "r", encoding="utf-8", errors="replace").read()
except OSError:
    sys.exit(1)
handler = {"git": gitconfig_is_safe, "cargo": cargoconfig_is_safe}[sys.argv[2]]
sys.exit(0 if handler(text) else 1)
PY
}
gitconfig_is_safe() { config_is_safe "$1" git; }
cargoconfig_is_safe() { config_is_safe "$1" cargo; }

CMD=(
    docker run --rm -i
    -e SPAWN_ENGINE_VIEW=container
    -e SPAWN_SANDBOX_INHERIT_HOST=auto
    -e SPAWN_TERMINAL_BACKEND=herdr
    -v "${DATA_DIR}:/var/lib/spawn:rw"
)
[ -z "$CONFIG_FILE" ] || CMD+=(-v "${CONFIG_FILE}:/etc/spawn/spawn.toml:ro" -e "SPAWN_CONFIG=/etc/spawn/spawn.toml")
[ -z "$REPO_DIR" ] || CMD+=(-v "${REPO_DIR}:/repo:rw" -e "SPAWN_GIT_REPO=/repo")

if [ -n "$HOST_HOME" ] && [ -d "$HOST_HOME" ]; then
    for rel in .rustup .cargo/bin .nvm .pyenv .asdf .mise .local/opt .local/share/mise; do
        [ -d "${HOST_HOME}/${rel}" ] && CMD+=(-v "${HOST_HOME}/${rel}:${CONTAINER_HOME}/${rel}:ro")
    done
    for rel in .cargo/config.toml .cargo/config; do
        if [ -f "${HOST_HOME}/${rel}" ]; then
            if cargoconfig_is_safe "${HOST_HOME}/${rel}"; then
                CMD+=(-v "${HOST_HOME}/${rel}:${CONTAINER_HOME}/${rel}:ro")
            else
                echo "warning: skipping host ${rel} (contains token, credential-provider, or URL credentials)" >&2
            fi
        fi
    done
    if [ -f "${HOST_HOME}/.gitconfig" ]; then
        if gitconfig_is_safe "${HOST_HOME}/.gitconfig"; then
            CMD+=(-v "${HOST_HOME}/.gitconfig:${CONTAINER_HOME}/.gitconfig:ro")
        else
            echo "warning: skipping host .gitconfig (contains inline credentials or auth headers)" >&2
        fi
    fi
fi

for var in http_proxy https_proxy no_proxy HTTP_PROXY HTTPS_PROXY NO_PROXY; do
    val="${!var-}"
    if [ -n "$val" ] && [[ "$val" != *"@"* ]]; then
        CMD+=(-e "${var}=${val}")
    fi
done

CMD+=("$IMAGE")
if [ "${#SPAWN_ARGS[@]}" -gt 0 ]; then CMD+=("${SPAWN_ARGS[@]}"); else CMD+=(doctor --json); fi

if [ "$DRY_RUN" -eq 1 ]; then
    printf '%q ' "${CMD[@]}"
    printf '\n'
    exit 0
fi
exec "${CMD[@]}"
