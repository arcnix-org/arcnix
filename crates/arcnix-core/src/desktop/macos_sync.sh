# macOS has BSD utilities rather than the GNU tools used by the Linux transport.
# Use Perl's system interfaces without installing a remote helper or packages.
if [ "$(uname -s)" = Darwin ]; then
    if [ ! -x /usr/bin/perl ]; then
        printf '%s\n' 'macOS desktop sync requires /usr/bin/perl' >&2
        exit 1
    fi
    flock() {
        /usr/bin/perl -MFcntl=:flock -e '
            open(my $lock, "<&=9") or die "Cannot open sync lock: $!\n";
            local $SIG{ALRM} = sub { die "Desktop sync lock timed out\n" };
            alarm 5;
            flock($lock, $ARGV[0] eq "-s" ? LOCK_SH : LOCK_EX)
                or die "Cannot lock desktop sync: $!\n";
            alarm 0;
            # Descriptor 9 in the parent shell retains this open-file lock.
        ' -- "$1"
    }
    sha256sum() {
        /usr/bin/perl -MDigest::SHA -e '
            binmode STDIN;
            print Digest::SHA->new(256)->addfile(*STDIN)->hexdigest, "\n";
        '
    }
    sync() {
        shift # -- or -d; the remaining arguments are files/directories to flush.
        if [ "${1:-}" = -- ]; then shift; fi
        /usr/bin/perl -MIO::Handle -e '
            for my $path (@ARGV) {
                open(my $file, "<", $path) or die "Cannot open sync path: $!\n";
                $file->sync or die "Cannot flush sync path: $!\n";
                close($file) or die "Cannot close sync path: $!\n";
            }
        ' -- "$@"
    }
    mv() {
        shift # -T or -fT: replace the path itself, including a directory symlink.
        shift # --
        /usr/bin/perl -e '
            die "Cannot replace a sync directory\n" if -d $ARGV[1] && !-l $ARGV[1];
            rename($ARGV[0], $ARGV[1]) or die "Cannot publish sync path: $!\n";
        ' -- "$@"
    }
    ln() {
        mode=$1
        shift; shift # -T/-s and --
        /usr/bin/perl -e '
            my ($mode, $source, $target) = @ARGV;
            ($mode eq "-s" ? symlink($source, $target) : link($source, $target))
                or die "Cannot link sync path: $!\n";
        ' -- "$mode" "$@"
    }
    head() {
        count=$2
        shift; shift # -c and byte count
        if [ "${1:-}" = -- ]; then shift; fi
        /usr/bin/perl -e '
            my $remaining = shift @ARGV;
            my $file = *STDIN;
            if (@ARGV) { open($file, "<", $ARGV[0]) or die "Cannot read sync path: $!\n"; }
            binmode $file; binmode STDOUT;
            while ($remaining > 0) {
                my $n = read($file, my $buffer, $remaining > 65536 ? 65536 : $remaining);
                defined($n) or die "Cannot read sync data: $!\n";
                last if !$n;
                print $buffer or die "Cannot emit sync data: $!\n";
                $remaining -= $n;
            }
        ' -- "$count" "$@"
    }
    arcnix_copy_slice() {
        /usr/bin/perl -e '
            my ($source, $target, $offset, $remaining) = @ARGV;
            open(my $input, "<", $source) or die "Cannot read staged sync data: $!\n";
            open(my $output, ">", $target) or die "Cannot stage sync data: $!\n";
            binmode $input; binmode $output;
            seek($input, $offset, 0) or die "Cannot seek sync data: $!\n";
            while ($remaining > 0) {
                my $n = read($input, my $buffer, $remaining > 65536 ? 65536 : $remaining);
                defined($n) && $n > 0 or die "Incomplete sync data\n";
                print $output $buffer or die "Cannot stage sync data: $!\n";
                $remaining -= $n;
            }
            close($output) or die "Cannot close staged sync data: $!\n";
        ' -- "$@"
    }
fi
