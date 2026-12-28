# shellcheck shell=sh
# POSIX-sh PostgreSQL URL parser matching libpq (pg_url_parse, pg_url_server, pg_url_export).

pg_url_decode() {
    case "$1" in *%*) ;; *) printf '%s' "$1"; return 0 ;; esac
    printf '%s' "$1" | LC_ALL=C awk '
        BEGIN { for (i = 0; i < 256; i++) hex[sprintf("%02x", i)] = i }
        {
            if (NR > 1) printf "\n"
            line = $0; out = ""
            while ((at = index(line, "%")) > 0) {
                out = out substr(line, 1, at - 1)
                code = tolower(substr(line, at + 1, 2))
                if (code ~ /^[0-9a-f][0-9a-f]$/) {
                    if (hex[code] != 0) out = out sprintf("%c", hex[code])
                    line = substr(line, at + 3)
                } else { out = out "%"; line = substr(line, at + 1) }
            }
            printf "%s", out line
        }'
}

pg_url_encode_host() {
    case "$1" in
    /*) printf '%s' "$1" | sed -e 's/%/%25/g' -e 's|/|%2F|g' -e 's/:/%3A/g' -e 's/@/%40/g' \
        -e 's/?/%3F/g' -e 's/#/%23/g' -e 's/ /%20/g' -e 's/,/%2C/g' ;;
    *:*) printf '[%s]' "$1" ;;
    *) printf '%s' "$1" ;;
    esac
}

pg_url_encode_component() {
    printf '%s' "$1" | sed -e 's/%/%25/g' -e 's/:/%3A/g' -e 's/@/%40/g' -e 's|/|%2F|g' \
        -e 's/?/%3F/g' -e 's/#/%23/g' -e 's/ /%20/g' -e 's/&/%26/g'
}

pg_url_parse() {
    pg_url_scheme=${1%%://*}
    case "$pg_url_scheme" in postgres | postgresql) ;; *) return 1 ;; esac
    pg_url_rest=${1#*://} pg_url_options=""
    case "$pg_url_rest" in
    *\?*) pg_url_query=${pg_url_rest#*\?} pg_url_rest=${pg_url_rest%%\?*} ;;
    *) pg_url_query="" ;;
    esac
    pg_url_authority=${pg_url_rest%%/*}
    case "$pg_url_rest" in
    */*) pg_url_database=$(pg_url_decode "${pg_url_rest#*/}") ;;
    *) pg_url_database="" ;;
    esac
    case "$pg_url_authority" in
    *@*) pg_url_userinfo=${pg_url_authority%@*} pg_url_hostport=${pg_url_authority##*@} ;;
    *) pg_url_userinfo="" pg_url_hostport=$pg_url_authority ;;
    esac
    case "$pg_url_userinfo" in
    *:*) pg_url_user=$(pg_url_decode "${pg_url_userinfo%%:*}") pg_url_password=$(pg_url_decode "${pg_url_userinfo#*:}") ;;
    *) pg_url_user=$(pg_url_decode "$pg_url_userinfo") pg_url_password="" ;;
    esac
    case "$pg_url_hostport" in
    *,*) return 1 ;;
    \[*\]:*) pg_url_host=${pg_url_hostport%%]*}; pg_url_host=${pg_url_host#\[}; pg_url_port=${pg_url_hostport##*]:} ;;
    \[*\]) pg_url_host=${pg_url_hostport#\[}; pg_url_host=${pg_url_host%]}; pg_url_port="" ;;
    *:*) pg_url_host=$(pg_url_decode "${pg_url_hostport%:*}") pg_url_port=${pg_url_hostport##*:} ;;
    *) pg_url_host=$(pg_url_decode "$pg_url_hostport") pg_url_port="" ;;
    esac
    pg_url_old_ifs=$IFS; IFS='&'
    case $- in *f*) pg_url_had_f=1 ;; *) pg_url_had_f=0; set -f ;; esac
    for pg_url_pair in $pg_url_query; do
        IFS=$pg_url_old_ifs
        pg_url_value=$(pg_url_decode "${pg_url_pair#*=}")
        case "$pg_url_pair" in
        host=*) pg_url_host=$pg_url_value ;;
        port=*) pg_url_port=$pg_url_value ;;
        user=*) pg_url_user=$pg_url_value ;;
        password=*) pg_url_password=$pg_url_value ;;
        dbname=*) pg_url_database=$pg_url_value ;;
        "") ;;
        *) pg_url_options=${pg_url_options:+$pg_url_options&}$pg_url_pair ;;
        esac
    done
    IFS=$pg_url_old_ifs
    [ "$pg_url_had_f" = 1 ] || set +f
    case "$pg_url_host" in *,*) return 1 ;; esac
    case "${pg_url_port:-5432}" in *[!0-9]*) return 1 ;; esac
    pg_url_port=${pg_url_port:-5432} pg_url_userinfo=""
    if [ -n "$pg_url_user" ]; then
        pg_url_userinfo=$(pg_url_encode_component "$pg_url_user")
        [ -z "$pg_url_password" ] || pg_url_userinfo="$pg_url_userinfo:$(pg_url_encode_component "$pg_url_password")"
    fi
    return 0
}

pg_url_server() {
    pg_url_parse "$1" || return 1
    printf '%s://%s%s:%s' "$pg_url_scheme" "${pg_url_userinfo:+$pg_url_userinfo@}" \
        "$(pg_url_encode_host "$pg_url_host")" "$pg_url_port"
}

pg_url_export() {
    pg_url_parse "$1" || return 1
    PGUSER=$pg_url_user PGHOST=$pg_url_host PGPORT=$pg_url_port
    export PGUSER PGHOST PGPORT
    if [ -n "$pg_url_password" ]; then PGPASSWORD=$pg_url_password; export PGPASSWORD; else unset PGPASSWORD; fi
    if [ -n "$pg_url_database" ]; then PGDATABASE=$pg_url_database; export PGDATABASE; else unset PGDATABASE; fi
    [ -n "$PGUSER" ] || unset PGUSER
    [ -n "$PGHOST" ] || unset PGHOST
}
