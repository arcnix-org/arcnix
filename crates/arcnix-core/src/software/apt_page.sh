# Run with Bash. Drain every producer even after filling the page, so a late
# APT or dpkg failure still fails the SSH command and never looks like success.
set -o pipefail
export LC_ALL=C
mode=$1
limit=$2
shift 2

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

names=
if [[ "$mode" == versions ]]; then names="$*"; fi
records "$@" | awk -F '\t' -v mode="$mode" -v limit="$limit" -v names="$names" '
    BEGIN {
        n = split(names, list, " ")
        for (i = 1; i <= n; i++) wanted[list[i]] = 1
    }
    length($0) >= 65536 { print "Package record exceeds 64 KiB" > "/dev/stderr"; exit 1 }
    {
        if (mode == "search") {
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
            # Preserve last-version-wins for duplicate dpkg records.
            if (mode == "installed") print
        } else if (count < limit) {
            seen[name] = 1
            count++
            print
        }
    }
'
