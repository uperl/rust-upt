# What `static_install.rs` leaves to the modules that come with perl. The first argument
# is what to do, the second a file with a list for that, each item ended by a NUL.
use strict;
use warnings;

my ($action, $list) = @ARGV;
open my $fh, '<', $list or die "Could not open $list: $!\n";
binmode $fh;
my @list = do { local $/ = "\0"; <$fh> };
close $fh;
s/\0\z// for @list;
@ARGV = ();

if ($action eq 'build') {
    while (my ($what, $from, $to, $section) = splice @list, 0, 4) {
        if ($what eq 'autosplit') {
            require AutoSplit;
            AutoSplit::autosplit($from, $to);
        }
        else {
            require Pod::Man;
            print "Manifying $to\n";
            Pod::Man->new(section => $section)->parse_from_file($from, $to);
        }
    }
}
elsif ($action eq 'test') {
    # The same as `make test` does.
    require File::Spec;
    require Test::Harness;
    undef *Test::Harness::Switches;
    unshift @INC, map { File::Spec->rel2abs($_) } 'blib/lib', 'blib/arch';
    Test::Harness::runtests(@list);
}
elsif ($action eq 'install') {
    require ExtUtils::Install;
    ExtUtils::Install::install({ read => '', @list }, 0, 0, 0);
}
else {
    die "unknown action $action\n";
}
