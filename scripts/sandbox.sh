# shellcheck shell=sh
# Bubblewrap build sandbox for untrusted code (sourced by deploy/deploy.sh).
# API: sandbox_ro <path>... | sandbox_rw <path>... | sandbox_env <k> <v> | sandbox_run <dir> <cmd...> | sandbox_fetch <dir> <cmd...>

if ! command -v bwrap >/dev/null 2>&1; then
    echo "sandbox: bwrap is required to build untrusted code" >&2; exit 3
fi

sandbox_cargo_home=${CARGO_HOME:-$HOME/.cargo}
sandbox_rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
sandbox_ro_paths="" sandbox_rw_paths="" sandbox_env_pairs="" sandbox_links=""

sandbox_ro() {
    for sandbox_path in "$@"; do
        [ -e "$sandbox_path" ] && sandbox_ro_paths="$sandbox_ro_paths$sandbox_path
"
    done
    return 0
}
sandbox_rw() {
    for sandbox_path in "$@"; do
        [ -e "$sandbox_path" ] || { echo "sandbox: $sandbox_path does not exist" >&2; return 1; }
        sandbox_rw_paths="$sandbox_rw_paths$sandbox_path
"
    done
}
sandbox_env() { sandbox_env_pairs="$sandbox_env_pairs$1=$2
"; }
sandbox_under_home() { case "$1" in "$HOME"/*) return 0 ;; esac; return 1; }
sandbox_bound() {
    sandbox_ifs=$IFS; IFS='
'
    for sandbox_bound_root in $sandbox_ro_paths; do
        case "$1" in "$sandbox_bound_root" | "$sandbox_bound_root"/*) IFS=$sandbox_ifs; return 0 ;; esac
    done
    IFS=$sandbox_ifs; return 1
}

sandbox_under_home "$sandbox_cargo_home/bin" && sandbox_ro "$sandbox_cargo_home/bin"
sandbox_under_home "$sandbox_rustup_home" && sandbox_ro "$sandbox_rustup_home"
for sandbox_tool in node npm npx; do
    sandbox_found=$(command -v "$sandbox_tool" 2>/dev/null) || continue
    sandbox_real=$(readlink -f "$sandbox_found")
    sandbox_under_home "$sandbox_real" || continue
    sandbox_root=$(dirname "$sandbox_real")
    [ "$(basename "$sandbox_root")" = bin ] && sandbox_root=$(dirname "$sandbox_root")
    case "$sandbox_root" in "$HOME" | "$HOME/.local") sandbox_root=$sandbox_real ;; esac
    sandbox_bound "$sandbox_real" || sandbox_ro "$sandbox_root"
    if [ "$sandbox_found" != "$sandbox_real" ] && sandbox_under_home "$sandbox_found" && ! sandbox_bound "$sandbox_found"; then
        sandbox_links="$sandbox_links$sandbox_real|$sandbox_found
"
    fi
done

sandbox_run() {
    sandbox_dir=$1; shift; sandbox_count=$#
    set -- "$@" bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp \
        --unshare-pid --unshare-net --die-with-parent --new-session
    # Mask host roots holding credentials/backups that untrusted build or test
    # code must never observe (mirrors scripts/rsi/gate.sh). /var/run is
    # normally a symlink to /run, so only add it when it is a real directory.
    set -- "$@" --tmpfs /run
    [ -d /var/run ] && [ ! -L /var/run ] && set -- "$@" --tmpfs /var/run
    [ -d /var/tmp ] && [ ! -L /var/tmp ] && set -- "$@" --tmpfs /var/tmp
    [ -d /var/backups ] && [ ! -L /var/backups ] && set -- "$@" --tmpfs /var/backups
    sandbox_runtime=/run/user/$(id -u)
    [ -d "$sandbox_runtime" ] && set -- "$@" --tmpfs "$sandbox_runtime"
    sandbox_socket_seen=
    for sandbox_socket in /run/docker.sock /var/run/docker.sock; do
        [ -S "$sandbox_socket" ] || continue
        sandbox_real=$(readlink -f "$sandbox_socket")
        case " $sandbox_socket_seen " in *" $sandbox_real "*) continue ;; esac
        sandbox_socket_seen="$sandbox_socket_seen $sandbox_real"
        set -- "$@" --ro-bind /dev/null "$sandbox_real"
    done
    case "${TMPDIR:-/tmp}" in / | /tmp | /tmp/) ;; *) [ -d "$TMPDIR" ] && set -- "$@" --tmpfs "$TMPDIR" ;; esac
    case "$HOME" in "" | /) ;; *) set -- "$@" --tmpfs "$HOME" ;; esac
    sandbox_ifs=$IFS; IFS='
'
    for sandbox_path in $sandbox_ro_paths; do set -- "$@" --ro-bind "$sandbox_path" "$sandbox_path"; done
    for sandbox_link in $sandbox_links; do set -- "$@" --symlink "${sandbox_link%%|*}" "${sandbox_link#*|}" ; done
    for sandbox_path in $sandbox_rw_paths; do set -- "$@" --bind "$sandbox_path" "$sandbox_path"; done
    set -- "$@" --dir /tmp/cargo-home
    for sandbox_name in registry git; do
        [ -e "$sandbox_cargo_home/$sandbox_name" ] &&
            set -- "$@" --ro-bind "$sandbox_cargo_home/$sandbox_name" "/tmp/cargo-home/$sandbox_name"
    done
    set -- "$@" --clearenv --setenv HOME "$HOME" --setenv PATH "$PATH" --setenv TMPDIR /tmp \
        --setenv CARGO_HOME /tmp/cargo-home --setenv CARGO_NET_OFFLINE true --setenv npm_config_cache /tmp/npm-cache
    [ -n "${LANG-}" ] && set -- "$@" --setenv LANG "$LANG"
    [ -n "${RUSTUP_HOME-}" ] && set -- "$@" --setenv RUSTUP_HOME "$RUSTUP_HOME"
    [ -n "${SPAWN_BUILD_SHA-}" ] && set -- "$@" --setenv SPAWN_BUILD_SHA "$SPAWN_BUILD_SHA"
    for sandbox_pair in $sandbox_env_pairs; do set -- "$@" --setenv "${sandbox_pair%%=*}" "${sandbox_pair#*=}"; done
    IFS=$sandbox_ifs
    set -- "$@" --chdir "$sandbox_dir" --
    while [ "$sandbox_count" -gt 0 ]; do set -- "$@" "$1"; shift; sandbox_count=$((sandbox_count - 1)); done
    "$@" </dev/null
}

# sandbox_fetch <dir> <cmd...>: run a network-enabled, filesystem-isolated step
# (cargo fetch). The host filesystem is read-only except a disposable CARGO_HOME
# bound into the sandbox; /run, /var/run, /var/tmp, /var/backups and $HOME are
# masked so host credentials (~/.config, ~/.local, ~/.cargo config) are hidden.
# The step runs from a scratch directory with --manifest-path so the repository
# .cargo/config.toml (which could configure credential providers) is never read.
# Fetched registry/git caches are merged back into the host CARGO_HOME only after
# the sandboxed process exits.
sandbox_fetch() {
    sandbox_dir=$1; shift; sandbox_count=$#
    sandbox_fetch_tmp=${TMPDIR:-/tmp}
    case "$sandbox_fetch_tmp" in /*) ;; *) sandbox_fetch_tmp="$PWD/$sandbox_fetch_tmp" ;; esac
    sandbox_fetch_home=$(mktemp -d "$sandbox_fetch_tmp/spawn-fetch-home.XXXXXX") || return 1
    sandbox_fetch_home=$(cd -- "$sandbox_fetch_home" && pwd -P) || return 1
    mkdir -p "$sandbox_fetch_home/work" "$sandbox_fetch_home/registry" "$sandbox_fetch_home/git" || {
        python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$sandbox_fetch_home" 2>/dev/null
        return 1
    }
    if [ -d "$sandbox_cargo_home" ]; then
        for sandbox_cache in registry/cache registry/index git/db; do
            [ ! -d "$sandbox_cargo_home/$sandbox_cache" ] ||
                cp -a --reflink=auto "$sandbox_cargo_home/$sandbox_cache" "$sandbox_fetch_home/${sandbox_cache%/*}/" 2>/dev/null || :
        done
    fi
    set -- "$@" bwrap --ro-bind / / --dev /dev --proc /proc \
        --unshare-pid --die-with-parent --new-session \
        --tmpfs /run \
        --tmpfs /tmp
    [ -d /var/run ] && [ ! -L /var/run ] && set -- "$@" --tmpfs /var/run
    [ -d /var/tmp ] && [ ! -L /var/tmp ] && set -- "$@" --tmpfs /var/tmp
    [ -d /var/backups ] && [ ! -L /var/backups ] && set -- "$@" --tmpfs /var/backups
    case "$sandbox_fetch_tmp" in / | /tmp | /tmp/) ;; *) [ -d "$sandbox_fetch_tmp" ] && set -- "$@" --tmpfs "$sandbox_fetch_tmp" ;; esac
    case "$HOME" in "" | /) ;; *) set -- "$@" --tmpfs "$HOME" ;; esac
    # Cargo walks upward from the fetch cwd for `.cargo/config.toml`; mask any
    # host `.cargo` config entry on the ancestors of the disposable fetch home
    # so host credentials/credential-providers can never be read.
    sandbox_fetch_parent=$sandbox_fetch_home
    while :; do
        sandbox_fetch_prev=$sandbox_fetch_parent
        sandbox_fetch_parent=$(dirname "$sandbox_fetch_parent")
        if [ -d "$sandbox_fetch_parent/.cargo" ]; then
            set -- "$@" --tmpfs "$sandbox_fetch_parent/.cargo"
        elif [ -e "$sandbox_fetch_parent/.cargo" ]; then
            set -- "$@" --ro-bind /dev/null "$sandbox_fetch_parent/.cargo"
        fi
        case "$sandbox_fetch_parent" in / | .) break ;; esac
        [ "$sandbox_fetch_parent" != "$sandbox_fetch_prev" ] || break
    done
    # A custom CARGO_HOME outside $HOME is not covered by the $HOME tmpfs;
    # mask it so host config.toml / credentials* are never readable.
    if [ -z "$HOME" ] || ! sandbox_under_home "$sandbox_cargo_home"; then
        if [ -d "$sandbox_cargo_home" ]; then
            set -- "$@" --tmpfs "$sandbox_cargo_home"
        elif [ -e "$sandbox_cargo_home" ]; then
            set -- "$@" --ro-bind /dev/null "$sandbox_cargo_home"
        fi
    fi
    sandbox_fetch_ifs=$IFS; IFS='
'
    for sandbox_path in $sandbox_ro_paths; do set -- "$@" --ro-bind "$sandbox_path" "$sandbox_path"; done
    for sandbox_link in $sandbox_links; do set -- "$@" --symlink "${sandbox_link%%|*}" "${sandbox_link#*|}"; done
    IFS=$sandbox_fetch_ifs
    set -- "$@" --bind "$sandbox_fetch_home" "$sandbox_fetch_home" \
        --ro-bind "$sandbox_dir" "$sandbox_dir" \
        --clearenv --setenv HOME "$HOME" --setenv PATH "$PATH" \
        --setenv TMPDIR "$sandbox_fetch_home/work" --setenv CARGO_HOME "$sandbox_fetch_home" \
        --setenv CARGO_NET_OFFLINE false
    [ -n "${LANG-}" ] && set -- "$@" --setenv LANG "$LANG"
    [ -n "${RUSTUP_HOME-}" ] && set -- "$@" --setenv RUSTUP_HOME "$RUSTUP_HOME"
    set -- "$@" --chdir "$sandbox_fetch_home/work" --
    while [ "$sandbox_count" -gt 0 ]; do set -- "$@" "$1"; shift; sandbox_count=$((sandbox_count - 1)); done
    sandbox_fetch_status=0
    "$@" </dev/null || sandbox_fetch_status=$?
    if [ "$sandbox_fetch_status" -eq 0 ]; then
        mkdir -p "$sandbox_cargo_home" 2>/dev/null || :
        for sandbox_cache in registry/cache registry/index registry/src git/db git/checkouts; do
            [ ! -d "$sandbox_fetch_home/$sandbox_cache" ] && continue
            mkdir -p "$sandbox_cargo_home/${sandbox_cache%/*}" 2>/dev/null || { sandbox_fetch_status=1; break; }
            cp -a --reflink=auto "$sandbox_fetch_home/$sandbox_cache/." "$sandbox_cargo_home/$sandbox_cache/" 2>/dev/null ||
                { sandbox_fetch_status=1; break; }
        done
    fi
    python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$sandbox_fetch_home" 2>/dev/null || :
    return "$sandbox_fetch_status"
}
