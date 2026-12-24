# Reads one regular file for the copilot, only if the opened file is the one the path names.
# $2 is the most bytes to print; the path comes on standard input.
IFS= read -r path || exit 40
[ -f "$path" ] || exit 40
exec 3< "$path" || exit 41
file=/proc/$$/fd/3
[ "$(readlink "$file"; printf x)" = "$path
x" ] || exit 43
# Another name of the file could be a private one, so it must have only this one. Not every file
# system counts names: Windows drives and unknown ones are not read. In hexadecimal: ext, btrfs,
# xfs, tmpfs, overlay, zfs, f2fs.
case $(stat -L -f -c %t "$file") in
ef53 | 9123683e | 58465342 | 1021994 | 794c7630 | 2fc12fc1 | f2f52010) ;;
*) exit 46 ;;
esac
meta() { stat -L -c '%F|%s %Y %a %u %g %Z %h' "$file"; }
before=$(meta) || exit 41
case $before in 'regular file|'* | 'regular empty file|'*) ;; *) exit 40 ;; esac
[ "${before##* }" = 1 ] || exit 45
printf '%s\0' "${before#*|}"
head -c "$2" <&3
[ "$before" = "$(meta)" ] || exit 42
