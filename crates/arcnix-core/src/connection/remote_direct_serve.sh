# Forced command of a temporary direct-copy key on the source server. It only
# reports the client's address (before the key is bound to it) and then
# serves the one planned source read-only: rsync's sender, from a fixed
# folder and name, with option letters limited to -rlpt. The client's path
# and any long options are refused. The generated assignments are shell-quoted; the
# name is passed as ./name so a leading '-' is never read as an option.
d=$(dirname "$0")
now=$(date +%s)
expires=$(cat "$d/expires" 2>/dev/null) || expires=0
case $expires in '' | *[!0-9]*) expires=0 ;; esac
if [ "$now" -gt "$expires" ]; then
    echo 'arcnix: the temporary key has expired' >&2
    exit 1
fi
c=${SSH_ORIGINAL_COMMAND-}
refuse() {
    echo "arcnix: refused command: $c" >&2
    exit 1
}
if [ -z "$c" ]; then
    [ -e "$d/ready" ] && refuse
    printf 'arcnix-direct %s\n' "${SSH_CLIENT%% *}"
    exit 0
fi
[ -e "$d/ready" ] || refuse
rest=${c#'rsync --server --sender -'}
[ "$rest" != "$c" ] || refuse
flags=${rest%%' '*}
case ${rest#"$flags"} in ' . '*) ;; *) refuse ;; esac
case $flags in '' | *[!A-Za-z.]*) refuse ;; esac
case ${flags%%e*} in '' | *[!lrpt]*) refuse ;; esac
cd "$parent" || exit 1
exec rsync --server --sender "-$flags" . "./$name"
