use strict;
use warnings;
use POSIX qw(SIGTERM SIG_BLOCK);

my ($dir, $line) = @ARGV;

sub record {
    my ($mode, $name, $text) = @_;
    open(my $file, $mode, "$dir/$name") or die "$name: $!";
    print {$file} "$text\n" or die "$name: $!";
    close($file) or die "$name: $!";
}

POSIX::sigprocmask(SIG_BLOCK, POSIX::SigSet->new(SIGTERM)) or die "sigprocmask: $!";
$SIG{TERM} = sub { };
record('>', 'pid', $$);
$| = 1;
print "$line\n";
POSIX::sigsuspend(POSIX::SigSet->new);
record('>>', 'ended', 'ended');
