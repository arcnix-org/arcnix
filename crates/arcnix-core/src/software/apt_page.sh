# Run with Bash. Drain every producer even after filling the page, so a late
# APT or dpkg failure still fails the SSH command and never looks like success.
set -o pipefail
export LC_ALL=C
mode=$1
limit=$2
offset=$3
shift 3

versions() {
    dpkg-query -W -f='${binary:Package}\t${Version}\t${db:Status-Abbrev}\n'
}

records() {
    case "$mode" in
        search) apt-cache --names-only search -- "$1" ;;
        installed) versions | sort -s -t $'\t' -k1,1 ;;
        versions) versions ;;
        *) return 2 ;;
    esac
}

awk_bin=awk
if command -v mawk >/dev/null 2>&1; then
    awk_bin=mawk
fi

names=
if [[ "$mode" == versions ]]; then names="$*"; fi

page() {
    "$awk_bin" -F '\t' -v mode="$mode" -v limit="$limit" -v names="$names" -v offset="$offset" '
    BEGIN {
        n = split(names, list, " ")
        for (i = 1; i <= n; i++) wanted[list[i]] = 1
    }
    length($0) >= 65536 { print "Package record exceeds 64 KiB" > "/dev/stderr"; exit 1 }
    {
        if (mode == "search") {
            # The first occurrence wins in search. Keep validating record
            # lengths, but skip parsing names after the lookahead row.
            if (count >= offset + limit) next
            pos = index($0, " - ")
            if (!pos) next
            name = substr($0, 1, pos - 1)
        } else {
            if (substr($3, 2, 1) != "i" || (length($3) > 2 && substr($3, 3, 1) != " ")) next
            name = $1
        }
        # Match validate_package before counting. The client validates again.
        if (length(name) > 128 || name !~ /^[a-z0-9][a-z0-9+.-]*[a-z0-9+.](:[a-z0-9-]+)?$/) next
        if (mode == "versions") {
            base = name
            sub(/:.*/, "", base)
            if (name in wanted || base in wanted) print
        } else if (name in seen) {
            if (mode == "installed" && seen[name] > offset) print
        } else if (count < offset + limit) {
            seen[name] = ++count
            if (count > offset) print
        }
    }
'
}

# Keep page rows streaming to the caller. Capture just the digest in memory
# and emit it last, even when the producer fails after a full page.
exec {rows_fd}>&1 || exit 1
digest=$(
    exec {hash_fd}> >(sha256sum) || exit 1
    hash_pid=$!
    records "$@" | tee "/dev/fd/$hash_fd" | page >&"$rows_fd"
    status=$?
    exec {hash_fd}>&-
    wait "$hash_pid" || exit 1
    exit "$status"
)
status=$?
[[ $digest =~ ^[0-9a-f]{64}"  -"$ ]] || exit 1
printf '%s\n' "$digest" || exit 1
exit "$status"
