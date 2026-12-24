# Reads one regular file for the copilot, only if the opened file is the one the path names.
# $2 is the most bytes to print; the path comes on standard input.
IFS= read -r path || exit 40
[ -f "$path" ] || exit 40
exec 3< "$path" || exit 41
file=/proc/$$/fd/3
[ "$(readlink "$file"; printf x)" = "$path
x" ] || exit 43
meta() { stat -L -c '%F|%s %Y %a %u %g %Z' "$file"; }
before=$(meta) || exit 41
case $before in 'regular file|'* | 'regular empty file|'*) ;; *) exit 40 ;; esac
printf '%s\0' "${before#*|}"
head -c "$2" <&3
[ "$before" = "$(meta)" ] || exit 42
