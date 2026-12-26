# shellcheck shell=sh
# Disposable PostgreSQL server for scripts/rsi/gate.sh (POSIX sh).
# Uses SPAWN_GATE_PG_IMAGE (docker image) or SPAWN_GATE_PG_BIN (host postgres/initdb dir).

gate_pg_image=${SPAWN_GATE_PG_IMAGE-}
gate_pg_bin=${SPAWN_GATE_PG_BIN-}
gate_pg=${gate_pg_image:-$gate_pg_bin}
gate_pg_pid=""
gate_pg_id=""
gate_pg_kind=""
gate_pg_prefix=""
gate_pg_ld_path=""
gate_pg_kept=""

gate_pg_rmtree() {
    [ -e "$1" ] || [ -L "$1" ] || return 0
    chmod -R u+w "$1" 2>/dev/null || :
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"
}

gate_pg_ld_library_path() {
    pg_ld_out=""
    for pg_ld_rel in lib lib64 usr/lib \
        root/usr/lib/x86_64-linux-gnu root/usr/lib/aarch64-linux-gnu root/usr/lib \
        root/lib/x86_64-linux-gnu root/lib/aarch64-linux-gnu root/lib; do
        pg_ld_dir=$1/$pg_ld_rel
        [ -d "$pg_ld_dir" ] && pg_ld_out=${pg_ld_out:+$pg_ld_out:}$pg_ld_dir
    done
    printf '%s' "$pg_ld_out"
}

# gate_pg_bwrap <root|-> <files dir> <data dir> <socket dir|-> <pwfile|-> <cmd...>
gate_pg_bwrap() {
    pg_root=$1 pg_files=$2 pg_data=$3 pg_sockets=$4 pg_pwfile=$5
    shift 5
    pg_ld_path=""
    if [ "$pg_root" = - ]; then
        pg_ld_path=$gate_pg_ld_path
    fi
    [ -z "$pg_ld_path" ] || set -- --setenv LD_LIBRARY_PATH "$pg_ld_path" "$@"
    set -- --ro-bind "$pg_files/passwd" /etc/passwd --ro-bind "$pg_files/group" /etc/group \
        --dev /dev --proc /proc --bind "$pg_data" /var/lib/postgresql/data \
        --unshare-all --die-with-parent --new-session \
        --clearenv --setenv PATH "$(sed -n 's/^PATH=//p' "$pg_files/env")" \
        --setenv LANG "$(sed -n 's/^LANG=//p' "$pg_files/env")" \
        --setenv PGDATA /var/lib/postgresql/data "$@"
    [ "$pg_sockets" = - ] || set -- --bind "$pg_sockets" /run/postgresql "$@"
    [ "$pg_pwfile" = - ] || set -- --ro-bind "$pg_pwfile" /tmp/pwfile "$@"
    if [ "$pg_root" != - ]; then
        bwrap --ro-bind "$pg_root" / --tmpfs /tmp "$@"
        return
    fi
    for pg_top in /bin /sbin /lib /lib32 /lib64 /libx32; do
        if [ -L "$pg_top" ]; then
            set -- --symlink "$(readlink "$pg_top")" "$pg_top" "$@"
        elif [ -d "$pg_top" ]; then
            set -- --ro-bind "$pg_top" "$pg_top" "$@"
        fi
    done
    case "$gate_pg_prefix/" in /usr/*) ;; *) set -- --ro-bind "$gate_pg_prefix" "$gate_pg_prefix" "$@" ;; esac
    [ ! -f /etc/ld.so.cache ] || set -- --ro-bind /etc/ld.so.cache /etc/ld.so.cache "$@"
    bwrap --ro-bind /usr /usr --tmpfs /tmp "$@"
}

gate_pg_users() {
    printf 'root:x:0:0:root:/root:/bin/sh\npostgres:x:%s:%s:postgres:/var/lib/postgresql:/bin/sh\n' \
        "$(id -u)" "$(id -g)" >"$1/passwd"
    printf 'root:x:0:\npostgres:x:%s:\n' "$(id -g)" >"$1/group"
}

gate_pg_identify() {
    if [ -n "$gate_pg_image" ] && [ -n "$gate_pg_bin" ]; then
        echo "gate: SPAWN_GATE_PG_IMAGE and SPAWN_GATE_PG_BIN are both set: the gate's server runs from one of them" >&2
        return 1
    fi
    if [ -n "$gate_pg_bin" ]; then
        case "$gate_pg_bin" in
        /?*) ;;
        *)
            echo "gate: SPAWN_GATE_PG_BIN=$gate_pg_bin is not an absolute path" >&2
            return 1
            ;;
        esac
        gate_pg_bin=${gate_pg_bin%/}
        if [ ! -f "$gate_pg_bin/postgres" ] || [ ! -x "$gate_pg_bin/postgres" ] ||
            [ ! -f "$gate_pg_bin/initdb" ] || [ ! -x "$gate_pg_bin/initdb" ]; then
            echo "gate: SPAWN_GATE_PG_BIN=$gate_pg_bin has no postgres and initdb" >&2
            return 1
        fi
        gate_pg_prefix=$(dirname "$gate_pg_bin")
        gate_pg_lang=${LANG:-C.UTF-8}
        gate_pg_ld_path=""
        case "$gate_pg_prefix/" in
        /usr/*) ;;
        *)
            # Self-contained PG bundles embed RUNPATH ($ORIGIN/../lib). Only set LD_LIBRARY_PATH
            # when postgres/initdb actually fail without it; forcing <pg_prefix>/lib into
            # LD_LIBRARY_PATH hijacks initdb's child /bin/sh on Arch Linux (bash -> libreadline).
            if ! env -u LD_LIBRARY_PATH "$gate_pg_bin/postgres" --version >/dev/null 2>&1 ||
                ! env -u LD_LIBRARY_PATH "$gate_pg_bin/initdb" --version >/dev/null 2>&1; then
                gate_pg_ld_path=$(gate_pg_ld_library_path "$gate_pg_prefix")
            fi
            ;;
        esac
        gate_pg_kind=programs
        gate_pg_id=$({
            if [ -n "$gate_pg_ld_path" ]; then
                LD_LIBRARY_PATH="${gate_pg_ld_path}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
                    "$gate_pg_bin/postgres" --version
            else
                "$gate_pg_bin/postgres" --version
            fi &&
                sha256sum "$gate_pg_bin/postgres" "$gate_pg_bin/initdb" | cut -d' ' -f1 &&
                echo "LANG=$gate_pg_lang"
        } | sha256sum | cut -d' ' -f1) || gate_pg_id=""
    else
        command -v docker >/dev/null 2>&1 || {
            echo "gate: SPAWN_GATE_PG_IMAGE=$gate_pg_image needs docker to read the image" >&2
            return 1
        }
        gate_pg_kind=image
        gate_pg_id=$(timeout 60 docker image inspect --format '{{.Id}}' "$gate_pg_image" 2>/dev/null) || {
            echo "gate: SPAWN_GATE_PG_IMAGE=$gate_pg_image: docker has no such image (docker pull it)" >&2
            return 1
        }
        gate_pg_id=${gate_pg_id#sha256:}
    fi
    case "$gate_pg_id" in
    '' | *[!0-9a-f]*)
        echo "gate: no id for the programs of $gate_pg" >&2
        return 1
        ;;
    esac
}

gate_pg_export() {
    mkdir "$1/root" || return 1
    container=$(timeout 60 docker create "sha256:$gate_pg_id") || return 1
    exported=0
    timeout 600 docker export -o "$1/root.tar" "$container" || exported=$?
    docker rm "$container" >/dev/null 2>&1
    if [ "$exported" -ne 0 ] || ! tar -x -C "$1/root" --exclude='dev/*' -f "$1/root.tar"; then
        echo "gate: could not export the image $gate_pg_image" >&2
        return 1
    fi
    rm -f "$1/root.tar"
    docker image inspect --format '{{range .Config.Env}}{{println .}}{{end}}' \
        "sha256:$gate_pg_id" | grep -E '^(PATH|LANG)=' >"$1/env"
    grep -q '^PATH=' "$1/env" || echo 'PATH=/usr/local/bin:/usr/bin:/bin' >>"$1/env"
    grep -q '^LANG=' "$1/env" || echo 'LANG=C.UTF-8' >>"$1/env"
    found=""
    old_ifs=$IFS
    IFS=:
    for bin in $(sed -n 's/^PATH=//p' "$1/env"); do
        [ -x "$1/root$bin/postgres" ] && [ -x "$1/root$bin/initdb" ] && found=1
    done
    IFS=$old_ifs
    [ -n "$found" ] || {
        echo "gate: the image $gate_pg_image has no postgres and initdb on its PATH" >&2
        return 1
    }
}

gate_pg_prepare() {
    gate_pg_identify || return 1
    gate_pg_cache=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-pg
    gate_pg_dir=$gate_pg_cache/$gate_pg_id
    gate_pg_root=-
    [ "$gate_pg_kind" != image ] || gate_pg_root=$gate_pg_dir/root
    if [ ! -f "$gate_pg_dir/ready" ]; then
        mkdir -p "$gate_pg_cache" && chmod 700 "$gate_pg_cache" || return 1
        (
            exec 6>>"$gate_pg_cache/$gate_pg_id.lock"
            if command -v flock >/dev/null 2>&1; then flock 6; fi
            [ ! -f "$gate_pg_dir/ready" ] || exit 0
            gate_pg_rmtree "$gate_pg_dir"
            made=$(mktemp -d "$gate_pg_cache/.$gate_pg_id.XXXXXX") || exit 1
            trap 'gate_pg_rmtree "$made"' EXIT
            mkdir "$made/template" "$made/users" && chmod 700 "$made/template" || exit 1
            made_root=-
            if [ "$gate_pg_kind" = image ]; then
                gate_pg_export "$made" || exit 1
                made_root=$made/root
            else
                printf 'PATH=%s:/usr/local/bin:/usr/bin:/bin\nLANG=%s\n' "$gate_pg_bin" "$gate_pg_lang" >"$made/env"
            fi
            cp "$made/env" "$made/users/env"
            gate_pg_users "$made/users"
            (umask 077 && od -An -N24 -tx1 /dev/urandom | tr -d ' \n' >"$made/password") || exit 1
            cp "$made/password" "$made/users/password"
            gate_pg_bwrap "$made_root" "$made/users" "$made/template" - "$made/users/password" \
                initdb --username=postgres --auth-local=scram-sha-256 --auth-host=scram-sha-256 \
                --pwfile=/tmp/pwfile --no-sync </dev/null >"$made/initdb.log" 2>&1 || {
                echo "gate: initdb of $gate_pg failed:" >&2
                tail -n 20 "$made/initdb.log" >&2
                exit 1
            }
            echo 'CREATE DATABASE spawn_test' | gate_pg_bwrap "$made_root" "$made/users" "$made/template" - - \
                postgres --single -c jit=off -D /var/lib/postgresql/data postgres >>"$made/initdb.log" 2>&1 || {
                echo "gate: the template of $gate_pg has no spawn_test" >&2
                exit 1
            }
            touch "$made/ready"
            mv -T "$made" "$gate_pg_dir" || exit 1
            trap - EXIT
        ) || {
            echo "gate: could not prepare the private test server from $gate_pg in $gate_pg_cache" >&2
            return 1
        }
    fi
    touch "$gate_pg_dir/ready"
}

gate_pg_keep() {
    gate_pg_said=""
    mkdir -m 700 "$1" || { gate_pg_said="cannot make $1"; return 2; }
    for _ in 1 2 3; do
        kept_password=$(cat "$gate_pg_dir/password" 2>/dev/null) &&
            cp -a --reflink=auto "$gate_pg_dir/template" "$1/template" 2>/dev/null &&
            [ "$(cat "$gate_pg_dir/password" 2>/dev/null)" = "$kept_password" ] &&
            [ -z "${SPAWN_GATE_TEST_PG_KEEP_FAIL-}" ] && {
            (umask 077 && printf '%s' "$kept_password" >"$1/password") || {
                gate_pg_said="cannot write $1/password"
                return 2
            }
            return 0
        }
        gate_pg_rmtree "$1/template"
        gate_pg_prepare || return 1
    done
    gate_pg_said="its template in $gate_pg_dir could not be copied whole: missing, or remade while it was copied, three times"
    echo "gate: the private test server's $gate_pg_said" >&2
    return 2
}

gate_pg_start() { # <dir> <jobs> [<option>]
    gate_pg_prepare || return 1
    mkdir -m 700 "$1" "$1/socket" "$1/users" || return 2
    cp "$gate_pg_dir/env" "$1/users/env" || return 2
    gate_pg_users "$1/users"
    gate_pg_started=$(date +%s%3N)
    if [ -z "$gate_pg_kept" ]; then
        gate_pg_keep "$1/kept" || {
            keep_rc=$?
            [ -z "$gate_pg_said" ] || printf '%s\n' "$gate_pg_said" >"$1/start.said"
            return "$keep_rc"
        }
        gate_pg_kept=$1/kept
    fi
    cp -a --reflink=auto "$gate_pg_kept/template" "$1/data" || return 2
    gate_pg_bwrap "$gate_pg_root" "$1/users" "$1/data" "$1/socket" - \
        postgres -c listen_addresses= -c unix_socket_directories=/run/postgresql \
        -c max_connections=$((100 + 50 * $2)) -c fsync=off -c synchronous_commit=off \
        -c full_page_writes=off -c max_wal_size=4GB -c jit=off ${3:+-c "$3"} </dev/null >"$1/server.log" 2>&1 &
    gate_pg_pid=$!
    gate_pg_socket=$1/socket/.s.PGSQL.5432
    waited=0
    until grep -q 'database system is ready to accept connections' "$1/server.log" 2>/dev/null; do
        if ! kill -0 "$gate_pg_pid" 2>/dev/null || [ "$waited" -ge 600 ]; then
            echo "gate: the private test server did not start:" >&2
            tail -n 20 "$1/server.log" >&2
            return 2
        fi
        sleep 0.05
        waited=$((waited + 1))
    done
    [ -S "$gate_pg_socket" ] && [ ! -h "$gate_pg_socket" ] || {
        echo "gate: the private test server made no socket at $gate_pg_socket" >&2
        return 2
    }
    gate_pg_password=$(cat "$gate_pg_kept/password") || return 2
    gate_pg_ms=$(($(date +%s%3N) - gate_pg_started))
}

gate_pg_stop() {
    [ -n "$gate_pg_pid" ] || return 0
    kill -KILL "$gate_pg_pid" 2>/dev/null || :
    wait "$gate_pg_pid" 2>/dev/null || :
    gate_pg_pid=""
}
