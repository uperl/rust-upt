# Evaluate the cpanfile named by the argument, and print its prerequisites.
#
# This does what Module::CPANfile does, which need not be installed. It has to work
# with only what comes with any perl, back to 5.8.
#
# Each line of the output is a record, of fields in hexadecimal. The last one is
# `done`, without which the output is not complete.

# First, so that the cpanfile does not see any variable of this.
sub UPT::CPANfile::evaluate { eval $_[0] }

package UPT::CPANfile;
use strict;

our ($phase, $feature) = ('runtime', undef);
my (@prereqs, @notes);

sub add {
    my ($relation, $module, @args) = @_;
    die "$relation needs the name of a module\n" unless defined $module && length $module;
    my $version = @args % 2 ? shift @args : 0;
    $version = sprintf 'v%vd', $version if ref \$version eq 'VSTRING';
    $version ||= 0;
    if (defined $feature) {
        push @notes, ['feature', $feature];
        return;
    }
    push @prereqs, ['prereq', $phase, $relation, $module, $version];
    my %options = @args;
    push @notes, ['option', $module, $_] for sort keys %options;
}

sub in_phase {
    (local $phase, my $code) = @_;
    $code->();
}

my %dsl = (
    on      => \&in_phase,
    feature => sub {
        my $code = pop;
        die "Usage: feature 'identifier', 'Description' => sub { ... }\n"
            unless @_ && ref $code eq 'CODE';
        local $feature = $_[0];
        $code->();
    },
    mirror => sub { push @notes, ['mirror', $_[0]] },
    osname => sub { die "osname is not supported\n" },
);
for my $relation (qw(requires recommends suggests conflicts)) {
    $dsl{$relation} = sub { add($relation, @_) };
}
for (['configure'], ['build'], ['test'], ['author', 'develop']) {
    my ($name, $in) = @$_;
    $in ||= $name;
    $dsl{"${name}_requires"} = sub {
        my @args = @_;
        in_phase($in, sub { add('requires', @args) });
    };
}
{
    no strict 'refs';
    *{"UPT::CPANfile::Sandbox::$_"} = $dsl{$_} for keys %dsl;
}

# Whatever the cpanfile prints is not to end up in the records.
open my $out, '>&STDOUT' or die "dup: $!\n";
open STDOUT, '>&STDERR' or die "dup: $!\n";

my $file = shift @ARGV;
my $code = do {
    open my $in, '<', $file or die "$file: $!\n";
    local $/;
    <$in>;
};
$code = '' unless defined $code;
(my $name = $file) =~ s/["\r\n]/?/g;
evaluate("package UPT::CPANfile::Sandbox;\nno warnings;\n# line 1 \"$name\"\n$code\n;1;\n");
if (my $error = $@) {
    print STDERR $error;
    exit 1;
}

for my $record (['perl', $]], @prereqs, @notes, ['done']) {
    my @fields = map { my $field = "$_"; utf8::encode($field) if utf8::is_utf8($field); $field }
        @$record;
    print {$out} join(' ', map { unpack 'H*', $_ } @fields), "\n";
}
close $out or die "write: $!\n";
