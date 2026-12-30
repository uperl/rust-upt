# upt

**Unified Perl Tool** — a `cargo`/`git`-style command multiplexer for working
with Perl, CPAN, and MetaCPAN from the shell.

`upt <command>` runs a built-in subcommand when one exists; otherwise it looks
for an executable named `upt-<command>` on your `PATH` and runs that, so
`upt foo` runs `upt-foo`. A handful of built-ins double as **drop-in
replacements** for existing CPAN command-line tools.

## Install

```sh
cargo install --git https://github.com/uperl/upt
```

## Usage

```
upt [OPTIONS] <COMMAND> [ARGS]...
```

Global options (given before the subcommand):

| Option            | Description                                     |
|-------------------|-------------------------------------------------|
| `--color <WHEN>`  | When to use colour: `always`, `never`, `auto`  |
| `--config <FILE>` | Use this [config file](#which-config-file), and not `$UPT_CONFIG` or the default |
| `-V`, `--version` | Print version                                  |
| `-h`, `--help`    | Print help (`upt -h <topic>` == `upt help <topic>`) |

## Built-in commands

### `upt help [SUBCOMMAND]`

Show the general help, a built-in subcommand's help, or — for an external
`upt-<name>` — run `upt-<name> --help`.

### `upt completions <SHELL>`

Print a shell completion script for `upt` to stdout. `SHELL` is one of `zsh`,
`bash`, `fish`, `powershell` or `elvish`. The script is generated from upt's
own command-line definitions, so it covers every built-in subcommand, their
options, and enumerated values such as `--color` or `upt cpan install
--source` (PowerShell and elvish scripts complete subcommands and options
only). It needs no config file, credentials or network access. Names of
CPAN modules, distributions and external `upt-<name>` commands are not
completed.

```sh
# zsh: put the script on $fpath (add `fpath+=~/.zfunc` before `compinit`
# in ~/.zshrc)
upt completions zsh > ~/.zfunc/_upt

# bash
upt completions bash > ~/.local/share/bash-completion/completions/upt

# fish
upt completions fish > ~/.config/fish/completions/upt.fish

# PowerShell
upt completions powershell >> $PROFILE

# elvish
upt completions elvish >> ~/.config/elvish/rc.elv
```

Regenerate the script after upgrading `upt` to pick up new commands and
options.

### `upt which [--json] <SUBCOMMAND>`

Report whether a subcommand is built in (`internal`) and/or resolves to an
`upt-<name>` executable on `PATH` (`external <path>`). Built-ins win when both
exist, but both are shown so shadowing is visible. `--all` lists every known
subcommand; `--all-legacy` lists just the drop-in replacements.

### `upt metacpan <QUERY> [--json | --raw | --curl]`

A command-line interface to the [MetaCPAN](https://metacpan.org) API. Each
document type is a sub-subcommand — `author`, `release`, `module`, `file`,
`source`, `pod`, `distribution`, `changes`, `download-url`, `download`,
`mirrors`, `search` — plus higher-level queries: `river` (reverse dependencies
of a distribution, or an author's current distributions, ranked by CPAN River
figures), `permissions` (PAUSE `06perms`), and `adoptable` (distributions up
for adoption). Results print as a table by default; `--json` emits
pretty-printed JSON, `--raw` dumps the HTTP request and response, and `--curl`
prints the equivalent `curl` command without making the request. Responses are
cached on disk (`upt metacpan cache path|status|clear`).

### `upt dist <STEP>`

Drive the build lifecycle of an *unpacked* CPAN distribution one step at a
time: `pre-configure`, `configure`, `build`, `test`, `install`, `clean`,
`distclean`. The steps form a pipeline — running one first runs any earlier
step that has not run yet — and progress is tracked per directory in the user
database, so re-running a step is cheap. `pre-configure` and `configure` also
print a prerequisite table (only the unmet rows unless `--all-prereqs`).
`--json` replaces the tables and live output with a single JSON envelope.

The interpreter to build with comes from a `[perl.<name>]` config section:
`--perl <name>` selects it, and without it `perl.default` is used — the same
resolution as [`upt perl exec`](#upt-perl).

### `upt cpan install <SPEC>...`

Install distributions from CPAN by name: resolve each `SPEC` (a module or
distribution name), download and unpack the release, then run the
[`upt dist`](#upt-dist-step) pipeline (`pre-configure` → `configure` → `build` →
`test` → `install`) on it, recursively installing any missing hard (`requires`)
prerequisites discovered at the `pre-configure` and `configure` steps. `--perl
<name>` selects the interpreter to build with (without it, `perl.default`);
`--no-test` (alias `--no-tests`) skips the test suite and does not install
`test`-phase prerequisites. `--recommended` and `--suggested` also install the
`recommends` and `suggests` prerequisites of every phase, recursively, as though
they were `requires` — so a failure to install one aborts the run.
`--try-recommended` and `--try-suggested` attempt the same prerequisites but log
and step over any that fail, so the run keeps going without them. (`--recommended`
conflicts with `--try-recommended`, and `--suggested` with `--try-suggested`.)
`--pure-perl` (alias `--pureperl`) builds every distribution without compiling
XS, passing `PUREPERL_ONLY=1` to `Makefile.PL` or `--pureperl-only` to `Build.PL`
at the configure step.

A `SPEC` is the name of a module or, when there is no such module, of a
distribution. Some names, such as `Moo`, are both: `--dist` takes every `SPEC`
for a distribution, and `--module` for a module. Neither tries the other when
there is none by that name. Prerequisites are always looked up as modules.

The index of a mirror can refer to several releases of a distribution. By the name of the
distribution, that is the newest one, by the version in the name of the archive.

A module that later releases dropped is still found in the last release that had it, so
what you ask for, or what it needs, can take several releases of a distribution. Each of
them is installed. If the older one replaces something newer that is needed, the newer one is
installed again after it, without running its tests again. If two releases each have the only
good version of something that the other one has too, they cannot be installed together, and
that is an error. A prerequisite that failed to install before in the same run is not tried
again, and is an error if it is not optional.

A `SPEC` can also be a local directory with an unpacked distribution or your own
working copy of one, such as `.`, `./Foo-Bar` or `/home/me/src/Foo-Bar`. It is taken
for a directory if it has a `/` in it (or a `\` on Windows), or is `.` or `..`, and for
a name otherwise: for a directory `Foo-Bar`, use `./Foo-Bar`. If there is no such
directory, that is an error, and CPAN is not asked. Both kinds can be given together,
and are handled in the order they are in.

* It is configured, built, tested and installed right there, so expect files such as
  `Makefile`, `blib/` and `MYMETA.json`. `upt` itself does not write there; logs are
  only in the run directory. It needs a `Makefile.PL` or `Build.PL`. Without a
  `META.json` or `META.yml`, as in many working copies, it is called what its
  directory is in the output and logs. What it really is comes from the `MYMETA.json`
  or `MYMETA.yml` that configuring it writes. If there is none of that either, it is
  installed without a record of it, with a warning.
* It is never skipped, even if its version is installed: it can have changes that are
  not released.
* Its prerequisites come from CPAN, as always, unless they are installed already. If
  they all are, nothing is fetched, not even the index of a mirror. If one of them is
  in a local directory too, put that first.

A `SPEC` can also be an archive of a distribution, by its URL or its path:

```sh
upt cpan install https://example.org/Foo-Bar-1.23.tar.gz
upt cpan install ./Foo-Bar-1.23.tar.gz
```

* A URL can be `https://`, `http://`, `ftp://` or `file:///absolute/path`. A path is taken
  for one like that of a directory is, so it has to have a `/` in it. CPAN is only asked
  for prerequisites.
* It can be anything that a release on CPAN can be: a `.tar`, also compressed with gzip,
  bzip2 or xz, or a `.zip`, with one directory in it. What it is called does not matter: what
  it is comes from its `META.json` or `META.yml`, or else from configuring it. If that is
  there but not valid, it is an error, except for `download` and `look`, which only warn.
* It is unpacked into the run directory, and built there. A local file is only read.
* There is nothing to check a download against, and a warning says so.
* It is never skipped, even if its version is installed, and is not taken for the release on
  CPAN of that version afterwards. There are no [reports](#reports-for-cpan-testers) about it.
* Unlike with a directory, its metadata is trusted to be up to date, as for a release: it
  can be installed [statically](#upt-cpan-install-spec), for one.
* User names, passwords and queries in URLs are not shown or logged.

What a distribution needs to be configured is what its `META.json` or `META.yml` says,
and nothing is added to that. If it has neither, like some old ones, that is taken to be
`Module::Build` for a `Build.PL`, or `ExtUtils::MakeMaker` for a `Makefile.PL`, and the
rest is what configuring it finds. The same goes for `upt dist`. A file that is there but
not valid is an error.

A `SPEC` that is already current is reported as skipped, and nothing is built:

* A module is current when the installed one has the version that it has in the
  latest release, according to MetaCPAN or the mirror's index. Its version is
  read from its source, without running it.
* A distribution is current when all of its latest release is known to be
  installed. That takes the record `upt` leaves of each install,
  `.meta/<dist>-<version>/install.json` in the architecture-specific library
  directory, which is also where `cpanm` puts its own, and the modules that perl
  finds have to match it.

`--reinstall` installs it anyway; prerequisites that are already satisfied are
still left alone.

Resolution follows `cpan.source`. With `metacpan` (the default) each SPEC goes
through the MetaCPAN `download_url` API. With `mirror`, the mirror's own index
(`<mirror-base-url>/modules/02packages.details.txt.gz`) is fetched once, when
something has to be looked up, and every SPEC — prerequisites included — is
looked up there; tarballs come from `<mirror-base-url>/authors/id/...` and
MetaCPAN is never contacted (the index has no checksums, so downloads are
unverified in this mode). `mirror-base-url` may be `http(s)://`, a
`file:///absolute/path` for a mirror on local disk, or `ftp://` (anonymous
unless the URL carries credentials; `ftps` is not supported). A redirect from
`https://` to `http://` is refused.

The `[cpan]` config section supplies the defaults; `--source <metacpan|mirror>`,
`--metacpan-base-url <url>` and `--mirror-base-url <url>` override
`cpan.source`, `cpan.metacpan-base-url` and `cpan.mirror-base-url` for a single
invocation.

`-v` (`--verbose`) also shows the output of the configure, build, test and
install steps on stderr while they run, for prerequisites too. Nothing else
changes: stdout and the logs are the same with or without it.

What is built cannot ask for input, like with `cpanm`, so that nothing waits for an
answer. All steps of all distributions, and a `cpanfile`, run with
`NONINTERACTIVE_TESTING=1` and `PERL_MM_USE_DEFAULT=1`, whatever these were, so that they
use their defaults, and find the end of the input if they read any. (One that opens the
terminal itself can still ask.) If something needs an answer:

* `--interactive` leaves these variables as they are and lets the steps read from stdin.
  It implies `--verbose`, to show what they ask, and the logs are kept as always.
* `interactive = true` in the `[cpan]` section of the config makes that the default, and
  `--non-interactive` overrides it.

The output still goes through `upt`, so a program that wants to write to a terminal may
not ask, or may show its questions late. Neither mode sets `AUTOMATED_TESTING` or anything
else that is about which tests to run. [`--smoke`](#smoking) does.

A distribution can say in its metadata that it can be installed without running its
`Makefile.PL` or `Build.PL`: `x_static_install`. `upt` then does that itself, following
version 1 of [`CPAN::Static::Spec`](https://metacpan.org/pod/CPAN::Static::Spec), and
reports `configure  ok (static install)`:

* What it needs only to be configured, such as `Module::Build::Tiny`, is not installed.
* The modules, scripts, manual pages, `share` directory and packlist go where they would
  have gone otherwise. Its tests are run as always, with `Test::Harness`.
* The usual way is taken if it declares another version, has `dynamic_config`, has no
  `META.json`, comes with a `blib`, or has `.xs` or `.PL` files to build; if the perl is
  missing one of its core modules that this takes; for one with scripts on Windows; and
  for local directories, whose metadata can be out of date. The log says why, except for
  directories.
* That is decided first. A step that fails is not tried again in the usual way.
* As there is no script that could do it, `upt` checks the perl version, the versions of
  the prerequisites once they are installed, and `conflicts`. It fails if any of them is
  not as the metadata says, also with `installdeps`. Only a prerequisite that cannot be
  there yet, since the two need each other, is let through.
* `--no-static-install` always runs the script, for prerequisites too.

`--ephemeral-build-deps` keeps only what is needed at runtime, such as for a container
image: each `SPEC`, its `runtime`-phase prerequisites, those of these, and so on. What is
only needed to configure, build and test something is installed into a temporary
directory instead, `ephemeral/` in the run directory, which is removed at the end, also
after an error.

* Everything is still built and tested as it would be. What went into the temporary
  directory is reported as `install  ok (ephemeral)`. All steps find it, and what is in
  its `bin`.
* What is installed already is used, and never removed.
* Something that is found to be needed at runtime after it was installed there is built
  again to be kept, but not tested again. `--retest-on-promotion` does test it again, such
  as for one with XS, where the second build could differ. It takes
  `--ephemeral-build-deps`, and `--no-test` still means no tests.
* If what needs it was configured by then, that is done again too, reported as
  `configure  ok (again)`, so that no path to the temporary directory is left in it. What
  that finds to be needed is installed as well.
* If a runtime prerequisite is already installed, but a newer version of it was installed
  temporarily, that version is installed to be kept too, so that nothing is built with one
  that is then removed. If the distribution that needs it does not allow that version, it
  is built without finding it instead, and it is an error if it needs it for that.
* The same goes for what a runtime prerequisite needs at runtime in turn, and so on. If
  something newer than what is installed was installed temporarily there, the build does not
  find that. Only if the build itself takes the newer version, or what is installed is not
  enough, is it installed to be kept. Nothing is replaced if something that is installed
  does not allow the new version, or something that it is being installed for. If the build
  needs that anyway, or something in the chain does at runtime, it is an error.
* What is installed needs what its `MYMETA.json` says, which `upt` and `cpanm` keep in
  `.meta/` next to the modules. `upt` does not know what others need, such as those from the
  packages of an operating system, and only looks at `requires` and `conflicts` there.
* This goes by what each distribution declares. One that needs, say, the shared library
  of an `Alien` at runtime has to have that as a `runtime` prerequisite, and does not
  work afterwards if it does not.
* The rest of the run directory is kept as always. In an image, remove `<cache>/upt` too.
* If `upt` is interrupted, the temporary directory is left there.

`--report` and `--save-report` make [reports for CPAN
Testers](#reports-for-cpan-testers) about what is tested, and [`--smoke`](#smoking) is for
smokers.

stdout stays terse — one line per step per distribution, plus the missing
prerequisites listed at `pre-configure` and `configure`. Everything else goes
under a per-run cache directory `<cache>/upt/cpan/<run-id>/` (`<run-id>` is a
UTC timestamp, so runs sort oldest-first; a `latest` symlink points at the
newest where symlinks are supported):

* `install.log` — the merged raw output of every build step.
* `<dist>-<version>/` — the unpacked tarball, with an `install.log` that has only
  the output of that distribution's steps. It is written as they run, and kept
  whether or not they succeed.
* `archives/<n>/` — the archives that were downloaded from a URL that was a `SPEC`.
* `<dist>-<version>.install.log` — the original of that log. If a build changes or
  removes the one in its directory, that is restored from this after each step. A
  directory by that name is left alone, and then this is the only log.
* `<dist>-<version>.<step>.json` — written as each step completes, with the same
  JSON body `upt dist <step> --json` produces.
* `<dist>-<version>.report.json` — the [report](#reports-for-cpan-testers) about it, if
  there is one.

### `upt cpan test <SPEC>...`

Test distributions from CPAN without installing them. This does what
[`upt cpan install`](#upt-cpan-install-spec) does, up to and including the `test`
step of each `SPEC`. What it needs, for its tests too, is installed. If its tests
fail, so does the command.

A `SPEC` is always built and tested, even if it is already installed. It can be a
local directory or an archive, as with `install`: `upt cpan test .`. The options are those of `install`, except that:

* there is no `--reinstall` or `--ephemeral-build-deps`;
* `--no-test` (`-n`) is only for prerequisites, which are then installed untested
  and without their own `test`-phase prerequisites. Each `SPEC` is still tested.

A distribution is not installed while it is being tested, even if it is a
prerequisite of itself or of one of its prerequisites. There is a warning about
that, and the build goes on without it.

If one `SPEC` is a prerequisite of another, it is installed for that as well. It is
then built twice, and the files of the second build are named
`<dist>-<version>.attempt-2`.

### Reports for CPAN Testers

`upt cpan install` and `upt cpan test` can report how the tests of releases from CPAN
went to [CPAN Testers](https://www.cpantesters.org/). That is off by default. **Reports
are public, and cannot be taken back.**

* `--report` sends each report as soon as it is made.
* `--save-report` only saves them, to look at them and send them later with
  [`upt cpantesters submit`](#upt-cpantesters-submit-report). CPAN Testers is not
  contacted.
* `--no-report` does neither, even if `report` in the
  [`[cpantesters]`](#configuration) section of the config is `"submit"` or `"save"`.

Set `email` in that section, and maybe `name`, to send reports. Both are public along with
them. There is nothing to register, and no password. Without `email`, `--report` only
saves them, with a warning. No Perl modules are needed for any of this.

There is a report about each `SPEC` and each prerequisite that is tested, and none about
what is not: with `-n`, only `upt cpan test` makes one, about each `SPEC`. The same goes
for what is already installed, for what `--ephemeral-build-deps` does not test again, for
local directories, for archives that are not found by name, and for the prerequisites that `installdeps` installs.

| Grade     | When |
|-----------|------|
| `PASS`    | The tests passed. |
| `FAIL`    | The tests failed. |
| `NA`      | It needs another version of perl, or says `OS unsupported`. |
| `UNKNOWN` | It could not be configured or built, or has no tests. |

These are the conventions of `CPAN::Reporter`. Like that, `upt` makes no report if a
prerequisite is missing, if a step was interrupted, or if configuring leaves no `Makefile`
or `Build` without saying why. One about the same release with the same grade is only made
once in a run.

Each report is saved in the run directory as `<dist>-<version>.report.json`, whether or not
it is sent. It has the output of the steps, `perl -V`, the versions of the prerequisites
and of common tools, and the environment variables from a fixed list that matter to a
build, such as `PATH`, `PERL5LIB` and `AUTOMATED_TESTING`. What looks like a password,
token, cookie or session ID is replaced with `***`: the values of environment variables
that are called like one, those in URLs and HTTP headers, and the like. That cannot find everything, and **paths are left as they are, which can have
your user name in them**. Use `--save-report` to look first.

Only the name and place of the archive tell that a release is from CPAN. There are no
reports about those under the author ID `LOCAL`, where `rust-cpan-overlay` puts what it
adds or changes. If your mirror has distributions of your own under another ID, `--report`
would tell the world about them.

A report that cannot be saved or sent is a warning, and does not change how the command
ends.

#### Smoking

`--smoke` is for those who run `upt cpan test` or `upt cpan install` to test for CPAN
Testers, rather than to use what they install:

```sh
upt cpan test --smoke FFI::Platypus
```

It implies `--report` and `--non-interactive`, and all steps of all distributions,
prerequisites too, run with `AUTOMATED_TESTING=1`, whatever that was. `AUTHOR_TESTING`,
`RELEASE_TESTING` and `EXTENDED_TESTING` are left as they are. Neither `--report` nor
`--non-interactive` implies `--smoke`. Nothing else changes: `-n` skips the same tests, and
makes no reports about them, and `install` skips what is already current unless there is
`--reinstall`.

`smoke = true` in the `[cpan]` section of the config makes that the default for these two
commands, and `--no-smoke` overrides it. What decides, first to last:

1. The options. `--save-report` with `--smoke` only saves the reports. `--smoke` with
   `--no-report`, `--interactive` or `--no-smoke` is an error. If only the config asks for
   smoking, `--no-report` and `--interactive` turn off that part of it, and
   `AUTOMATED_TESTING=1` is still set.
2. `--smoke`, which goes before `interactive` and `report` in the config, even
   `report = "save"`.
3. `smoke = true` in the config, which goes before `interactive = true` and
   `report = "off"`, but only saves the reports with `report = "save"`.
4. `interactive` and `report` in the config.

### `upt cpan installdeps <SPEC>...`

Install the prerequisites of distributions from CPAN, but not the distributions
themselves, like `cpanm --installdeps`. Each `SPEC` is found, downloaded and unpacked
like [`upt cpan install`](#upt-cpan-install-spec) does it, and what it needs to be
configured, built, tested and used is installed, recursively. The `SPEC` itself is
never built, tested or installed. If a prerequisite cannot be installed, the command
fails.

A `SPEC` is configured, once its `configure`-phase prerequisites are installed, only
if that could change its other prerequisites. If its metadata says that they are
static (`dynamic_config` is false), they are taken from there, and `configure` is
reported as skipped. If it is eligible for a static install, its `configure`-phase
prerequisites are left out too. A `SPEC` that is a local directory, as with `install`, is always
configured, since its metadata can be out of date: `upt cpan installdeps .`.

This is done even if the `SPEC` is already installed. Prerequisites that are already
satisfied are left alone. The options are those of `install`, except that there is no
`--reinstall`. Unlike with [`upt cpan test`](#upt-cpan-test-spec), `--no-test` (`-n`)
leaves out the `test`-phase prerequisites of the `SPEC` as well as those of its
prerequisites, which are then installed untested.

With [`--ephemeral-build-deps`](#upt-cpan-install-spec), only the `runtime`-phase
prerequisites of the `SPEC` are installed and kept. Those for building and testing it are
not installed at all, since that is not done, and those for configuring it only if it is
configured, and then temporarily. What its prerequisites need for that is there while
they are built.

If a local directory has a `cpanfile`, the prerequisites in that are installed as
well. There need not be anything else, so this also works for a project that is not a
distribution. A `SPEC` can be such a file itself, too:

```
upt cpan installdeps .
upt cpan installdeps ./cpanfile
```

* **A `cpanfile` is Perl code, and is run** with the selected perl, so only use one that
  you trust. That is done like `Module::CPANfile` does it, but that need not be
  installed. What it prints is logged, and shown with `--verbose`, like the output of
  the other steps.
* For a directory with a `Makefile.PL` or `Build.PL`, what is in the `cpanfile` is added to what configuring it finds. Without
  metadata that is the same, and without a script it is added to what is in the
  metadata. A module that is in both has to satisfy both.
* For a file, only what is in there counts, whatever is next to it. It has to be called
  `cpanfile`, `cpanfile.*` or `*.cpanfile`.
* The `configure`, `build`, `test` and `runtime` phases are used, but not `develop`.
  `--no-test`, `--recommended` and such work as for a distribution.
* The latest release of a module is installed. If that does not satisfy the version in
  the `cpanfile`, such as `< 2` or `== 1.5`, the command fails after installing it.
* It also fails if the perl is not one that the `cpanfile`, or the metadata next to it,
  allows, and then before it installs or configures anything if it can tell by then.
* It fails too if a module is installed, once the prerequisites are, in a version that
  the `cpanfile`, or the metadata next to it, has under `conflicts`. Without a
  `cpanfile`, `conflicts` is only looked at for a static install.
* Options that say where a module comes from, such as `git`, `url` or `dist`, are not
  supported. The command fails, before it installs anything for the `cpanfile`, if a
  module with one is needed, even if it is installed already. With `--try-recommended`
  or `--try-suggested`, such a module is skipped with a warning.
* Not supported, with a warning: optional features (`feature`), which are not
  installed, and `mirror`.
* Only `installdeps` uses a `cpanfile`, and not the one in a release from CPAN or another
  archive.

As with `test`, a `SPEC` is not installed for itself or for one of its own
prerequisites, with a warning, but it is if another `SPEC` needs it.

### `upt cpan download <SPEC>`

Download a release from CPAN and unpack it, and print the absolute path of its
directory. That is all there is on stdout, and the rest is on stderr, so it can be used
in a script:

```sh
cd "$(upt cpan download JSON::PP)"
```

`SPEC` is one name of a module or distribution, and is found, downloaded, verified and
unpacked like [`upt cpan install`](#upt-cpan-install-spec) does it, into a run directory
of the same kind. The directory is kept. Nothing is configured, built, tested or
installed, prerequisites are not looked at, and no perl is needed.

The options are those of `install` that are about finding a release: `--module`,
`--dist`, `--source`, `--metacpan-base-url` and `--mirror-base-url`. A `SPEC` can be the URL
or path of an archive here too, but not a local directory or `cpanfile`.

`-v` (`--verbose`) also shows how the release is found, where it is downloaded from,
its checksum if that is known and was verified, and where it is unpacked. All of that
is on stderr, and nothing else changes.

### `upt cpan look <SPEC>`

Do what [`upt cpan download`](#upt-cpan-download-spec) does, with the same options, and
run an interactive shell in the directory, like `cpanm --look`:

```sh
upt cpan look JSON::PP
```

The shell is the one in `$SHELL` or, if that is not set or cannot be run, `/bin/sh`. On
Windows, `%COMSPEC%` and then `cmd.exe` are tried after `$SHELL`, which Git Bash sets,
for one. A relative path or a name in these is looked up from where you run the command,
and never in the release. When the shell exits, so does the command, with the same
status, and you are back where you were. The directory is kept.

### `upt cpantesters submit <REPORT>...`

Send reports to CPAN Testers that [`upt cpan`](#reports-for-cpan-testers) saved. Each
`REPORT` is a file, or a run directory for all reports in it:

```
upt cpan test --save-report Foo::Bar
upt cpantesters submit ~/.cache/upt/cpan/latest
```

* What is sent is what is in the file, from when it was tested, along with the `name` and
  `email` in the config. You can edit the file before that, such as to remove something.
  It is checked first, and left as it is.
* What became of it is in `<dist>-<version>.report.submission.json` next to it, with the ID
  that CPAN Testers gave it. One that was submitted is skipped from then on.
* A report is locked while it is sent. Another `upt` that is to send the same one waits, and
  then skips it.
* CPAN Testers does not notice duplicates. If there was no answer, the report may have
  arrived or not. It is not taken for submitted then, and there is a warning when it is
  sent again.
* If one fails, the others are still sent. The exit status is 1 if any did.

### `upt minicpan`

Create or update a minimal local CPAN mirror, to install from without a network.
It is in `~/minicpan`, or where `--directory` says. All of CPAN's current releases
take several gigabytes. To install from it with `upt cpan`:

```
upt cpan install --source mirror --mirror-base-url file:///home/me/minicpan Foo::Bar
```

or always, with this in the configuration file:

```toml
[cpan]
source = "mirror"
mirror-base-url = "file:///home/me/minicpan"
```

and with `cpanm`:

```
cpanm --mirror file:///home/me/minicpan --mirror-only Foo::Bar
```

The mirror has `modules/02packages.details.txt.gz` and, in `authors/id/`, the archives
that this index refers to and the `CHECKSUMS` of each directory with any of them, all
as they are upstream. That is all those two need, also for `cpanm --verify`. (That needs
`Module::Signature`: without it, `cpanm` has a warning, and does not verify anything.)
There are no other releases, and nothing else for other clients.

`CHECKSUMS` are copied unchanged, whether signed or not, so they also list archives that
the mirror does not have. `upt` itself does not check their signatures, and only compares
an archive with them to [replace it with another](#verifying-a-mirror). If they do not have the right checksum of an archive in the index,
there is a warning.

The upstream is `cpan.mirror-base-url`, whatever `cpan.source` is, unless
`--mirror-base-url` gives another: an `http(s)://`, `ftp://` or `file://` URL, or the
path of a local mirror. If the configured one is `~/minicpan` or the mirror to
update, as in the example above, `https://www.cpan.org/` is used instead. If
`--mirror-base-url` is the mirror to update, that is an error.

Run it again to update the mirror. Only archives that are missing or damaged are
downloaded, and only `CHECKSUMS` that are missing or changed, or that do not have all
the archives of the index in their directory. The new index is put in place once they
are all there, together with the `CHECKSUMS` that replace others, and after that what
the index does not refer to is removed. If anything fails, such as when the upstream
does not have some `CHECKSUMS`, so does the command. The mirror can still be used with
the index and `CHECKSUMS` it had, and another run goes on from there.

Replacing the index and `CHECKSUMS` can be undone, but it is not atomic: they are
replaced one after the other, at the end of the update, and clients do not wait for that.
One that uses the mirror at that moment can find new `CHECKSUMS` with the old index, and
`cpanm --verify` can then refuse an archive that is fine. Trying again helps. If `upt` is
interrupted right then, such as by a power failure, the mirror stays like that until
`upt minicpan` is run again. It first puts the old files back, and tells so. (With both
`--prune-only` and `--prune-dry-run`, it does not.) So after an interrupted update, run it
again before you rely on the mirror.

A mirror that an earlier `upt` made without `CHECKSUMS` gets them the next time it is
updated. That earlier `upt` cannot update it anymore.

#### Verifying a mirror

An update does not read what is there if its size and modification time are as they were,
so it does not notice every damage, such as from a bad disk. `--verify` reads all archives
that the new index refers to, and their `CHECKSUMS`:

```
upt minicpan --verify
```

* Each is compared with the SHA-256 it had when it was accepted. For an archive without
  one, such as from another tool, it is checked whether it looks complete, as always, and
  its SHA-256 is saved.
* One that is damaged is downloaded again, and listed on stderr as `damaged:`.
* If the upstream has another archive by that name than what was accepted before, it is
  only taken if the upstream's `CHECKSUMS` have its checksum, with a warning. It is put in
  place together with these `CHECKSUMS` and the index. This goes for every update that has
  to replace an archive.
* If one cannot be replaced, the command fails, and the index stays as it was, like for any
  update. The damaged file stays there until then. The next update reads it again, and
  everything else that was not verified yet, even without `--verify`.
* This tells whether the files are still what they were, and **not whether they are what
  their authors uploaded**: no signature is verified. That is what `cpanm --verify` is
  for.
* It needs the upstream, so it cannot be used with `--prune-only`. The other options for
  what is removed work as always.

#### What is removed

Only archives and `CHECKSUMS` that belong to the mirror are removed: those `upt minicpan`
downloaded, or found there when an index referred to them. `CHECKSUMS` stay as long as
the index refers to any archive in their directory. If you use it on a mirror
made by another tool, that mirror's older releases stay, unless you use
`--prune-untracked`. The list is in `.upt-minicpan/` in the mirror; leave that there.
`authors/id` can be a symbolic link, to have the archives elsewhere, but nothing is
removed through one further down: that is an error, and is tried again next time.

These options are about what is removed. They can be combined:

* `--prune-only` does not update the mirror, and only removes what the index that it
  has does not refer to. This does not need the network.
* `--prune-dry-run` lists what would be removed, and does not remove it. The mirror is
  still updated, unless there is `--prune-only` too: then nothing is changed at all.
* `--prune-untracked` also removes **everything else** in the mirror's `authors/` and
  `modules/`: all files there that are neither the index, nor archives it refers to, nor
  the `CHECKSUMS` for those. Files outside of those two are left alone, and symbolic links
  are not followed. It still updates the mirror first, without `--prune-only`. It
  refuses to work if either directory exists but there is no index yet.

To see what `--prune-untracked` would remove from a mirror:

```
upt minicpan --prune-only --prune-untracked --prune-dry-run
```

### `upt perl <SUBCOMMAND>`

Build a `perl`, run a configured one, and manage the named `perl-wrapper` configurations in
the `[perl.<name>]` sections of the config file. See [`upt perl`](#upt-perl)
below for the individual subcommands.

## Drop-in replacements

These built-ins reproduce the command-line interface of an existing CPAN tool.
Run them as `upt <name>`, or symlink/copy the `upt` binary to the legacy name
and run it directly.

### `upt perlbuild` (also as `perl-build`)

Build and install a `perl` from source — a drop-in replacement for
[`perl-build`](https://metacpan.org/dist/Perl-Build). Accepts a version
(resolved through MetaCPAN), a URL, a source tarball, or `blead`, followed by
an install prefix and optional `./Configure` options. Devel::PatchPerl
fix-ups are applied via the external `patchperl` when available, otherwise
in-process with the bundled [`patch-perl`](https://github.com/uperl/rust-patch-perl)
crate; see `perlbuild.patch-perl` in the config.

### `upt patchperl` (also as `patchperl`)

Patch a Perl source tree so it builds on a modern toolchain — a drop-in
replacement for [`patchperl`](https://metacpan.org/dist/Devel-PatchPerl).
Takes the source tree (default `.`) and, optionally, the Perl version to patch
as (otherwise read from `patchlevel.h`).

## `upt perl`

Work with the named [`perl-wrapper`][perl-wrapper] configurations in the
`[perl.<name>]` sections of the config file.

### `upt perl build`

Build a `perl` from source, install it, and register it as a `[perl.<name>]`, so that
`upt perl exec`, `upt cpan` and the others can use it.

```
upt perl build <source> [--perl <name>] [--prefix <dir>] [options]
```

`<source>` is a version on CPAN, `blead`, an `http(s)://` URL, or the path of a source
tarball.

```sh
upt perl build 5.42.0
upt perl build 5.42.0 -Dusethreads --perl 5.42.0-threaded \
    --prefix ~/opt/perl/5.42.0-threaded
upt perl build 5.43.5 --test
upt perl build blead --no-man -j 8
upt perl exec --perl 5.42.0 -- -v
```

* It is installed to `~/opt/perl/<version>` and called `<version>`, or `blead` for that.
  `--prefix` and `--perl` change either, so there can be several of the same version.
* **Nothing is replaced.** It is an error if there is a `[perl.<name>]` already, or anything
  at the prefix, even an empty directory. That is checked first, as far as the name and the
  prefix are known then, and again before it is built.
* For a URL or a tarball, the version is that in the source, if the directory in it is
  called `perl-<version>` like that of a release. For others, such as a snapshot from a
  repository, it takes both `--perl` and `--prefix`.
* It is only registered once it is installed, and runs, and is the right version. The other
  things in the config are left as they are, and so is `perl.default`: use
  [`upt perl select`](#upt-perl-select) for that.
* `-D`, `-U` and `-A` are for `./Configure`, as `-Dusethreads` or `-D usethreads`, in the
  order that they are in. None of them can have anything installed outside of the prefix, so
  `-Dprefix` (use `--prefix`), the `install...` variables, and `-Aeval:` are refused, and
  directories such as `-Dsitelib` have to be inside.
* For a development release, such as 5.43.5, and for `blead`, there is `-Dusedevel` too,
  without which it cannot be built. Its executables have the version in their name, such as
  `perl5.43.5`, and are linked to names without it.
  `--no-symlink-devel-executables` does not do that, and registers `perl5.43.5` instead.
  `--symlink-devel-executables` does it for other releases.
* `--test` runs its tests, and installs it only if they pass. `-j` (`--jobs`) is how many
  jobs there are at a time, or else as many as there are CPUs. `--no-man` leaves out the
  manual pages.
* What is in the environment for `make` or for installing something is not passed on, such
  as `DESTDIR`, `MAKEFLAGS` and `PERL_BUILD_INSTALL_OPTIONS`, for the same reason. `upt
  perlbuild` still uses them.
* It is built in a temporary directory, which is removed at the end, but kept if something
  goes wrong. `--build-dir` and `--tarball-dir` are for other places, which are kept.
* It is patched like by [`upt perlbuild`](#upt-perlbuild-also-as-perl-build), according to
  `perlbuild.patch-perl` in the config. `--patches` is for a plugin of an external
  `patchperl`.
* Versions are looked up at `cpan.metacpan-base-url`.

The prefix is made before the build, so that no other build can use it, and removed if that
fails. If installing it fails half way, or `upt` is interrupted, it is still there, and has to
be removed before you try again.

### `upt perl exec`

Run `perl` through the wrapper built from a `[perl.<name>]` section.

```
upt perl exec [--perl <name>] [-- <perl options>...]
```

* `--perl <name>` selects the `[perl.<name>]` config section. Without it, the
  section named by `perl.default` is used.
* Everything after `--` is passed straight to `perl`.
* The command exits with `perl`'s own status.

```sh
upt perl exec --perl dev -- -E 'say "$^X $]"'
```

### `upt perl register`

Add a new `[perl.<name>]` section to the config file (comments and other
sections are preserved).

```
upt perl register <perl binary> --perl <name> [--make <path>]
                   [--install-base <dir>] [--lib <dir>]...
```

* `--perl <name>` is required and must not already be a `[perl.<name>]` in the
  config (nor the reserved name `default`).
* `--make` defaults to `$Config{make}` of the given interpreter.
* `--install-base` and `--lib` are optional; `--lib` may be repeated.

```sh
upt perl register /opt/perl-5.40/bin/perl --perl dev \
    --install-base ~/perl5 --lib ~/code/lib
```

### `upt perl select`

Point `perl.default` at an already-registered `[perl.<name>]` — the section
`upt perl exec` uses when it is run without `--perl` (comments and other
sections are preserved).

```
upt perl select --perl <name>
```

* `--perl <name>` is required and must already be a `[perl.<name>]` in the
  config (register it first; the reserved name `default` is rejected).

```sh
upt perl select --perl dev
```

### `upt perl list`

List the names of the `[perl.<name>]` sections in the config file, one per
line and sorted. `perl.default` is not shown.

```
upt perl list [--json]
```

* `--json` (`-j`) prints the names as a JSON array of strings instead.

```sh
upt perl list
upt perl list --json
```

### `upt perl default`

Print the name of `perl.default` — the section `upt perl exec` uses when it
is run without `--perl`. Exits non-zero when `perl.default` is not set.

```
upt perl default [--json]
```

* `--json` (`-j`) prints the name as a single-element JSON array of strings.

```sh
upt perl default
upt perl default --json
```

### `upt perl info`

Show every setting of one `[perl.<name>]` section — a `Field` / `Value`
table by default, or a JSON object with `--json`.

```
upt perl info [--perl <name>] [--json]
```

* `--perl <name>` selects the section. Without it, the `perl.default`
  section is shown (an error if `perl.default` is unset).
* Unset optional settings render as a fallback note in the table
  (`(first perl on PATH)`, `(none)`, …) and as `null` / `[]` in JSON.
* `--json` (`-j`) keys: `name`, `default` (bool), `perl`, `make`,
  `install-base`, `lib` (array).

```sh
upt perl info
upt perl info --perl dev --json
```

[perl-wrapper]: https://github.com/uperl/rust-perl-wrapper

## External commands

Any executable named `upt-<name>` on your `PATH` can be run as `upt <name>`,
with every following argument forwarded verbatim.

## Configuration

`upt` writes a starter `config.toml` on first run and reads it on every
invocation. `upt perl register`, `select` and `build` change it, and leave a
`config.toml.lock` next to it, to do that one at a time:

```toml
[global]
# "always", "never", or "auto" (colour when stdout is a TTY and NO_COLOR is unset)
color = "auto"

[perlbuild]
# How `upt perlbuild` and `upt perl build` apply Devel::PatchPerl fix-ups:
#   "auto"     - external `patchperl` if on PATH, else the bundled crate
#   "external" - only the external `patchperl` (warn and skip if missing)
#   "internal" - only the bundled patch-perl crate
#   "off"      - apply no fix-ups
patch-perl = "auto"

[dist]
# Which build tool `upt dist` prefers for a distribution shipping BOTH
# `Build.PL` and `Makefile.PL` (ignored otherwise); `upt dist --prefer`
# overrides it:
#   "auto" - follow the build library's own choice
#   "mb"   - prefer `Build.PL` (Module::Build)
#   "eumm" - prefer `Makefile.PL` (ExtUtils::MakeMaker)
prefer = "auto"

[cpan]
# Where `upt cpan install` fetches releases from:
#   "metacpan" - resolve and download through the MetaCPAN API
#   "mirror"   - fetch from a configured CPAN mirror
source = "metacpan"
mirror-base-url = "https://www.cpan.org/"          # used when source = "mirror"
metacpan-base-url = "https://fastapi.metacpan.org/v1/"  # used when source = "metacpan"
# Whether what `upt cpan install`, `test` and `installdeps` build can ask for input;
# `--interactive` and `--non-interactive` override it
interactive = false
# Whether `upt cpan install` and `test` are for smoking, which sends public reports to
# CPAN Testers; `--smoke` and `--no-smoke` override it
smoke = false

[cpantesters]
# What `upt cpan install` and `upt cpan test` do about the results of tests:
#   "off"    - nothing
#   "submit" - send a report to CPAN Testers, where it is public
#   "save"   - only save the report, for `upt cpantesters submit`
# `--report`, `--save-report` and `--no-report` override it
report = "off"
name = "Your Name"                 # optional, and public
email = "you@example.com"          # needed to send reports, and public
api-base-url = "https://api.cpantesters.org/"

# Named perl-wrapper configurations for `upt perl`. Each [perl.<name>] table
# builds one perl-wrapper object.
[perl]
# The [perl.<name>] used when `upt perl exec` runs without `--perl`
# (so a perl entry cannot itself be named "default").
default = "dev"

[perl.dev]
perl = "/opt/perl-5.40/bin/perl"   # default: first `perl` on PATH
make = "/usr/bin/gmake"            # default: first `make` on PATH
install-base = "/home/me/perl5"    # local::lib / INSTALL_BASE prefix
lib = ["/home/me/code/lib"]        # prepended to PERL5LIB
```

### Which config file

The first of these is used:

1. `--config <FILE>`, before the subcommand;
2. the environment variable `UPT_CONFIG`, which is the path of a file, and not of a
   directory;
3. the default one for the platform, below.

That goes for every command, also for those that change the config, and for `upt` by the name
of a [drop-in replacement](#drop-in-replacements), which has no `--config`. So this uses the
same one everywhere:

```dockerfile
COPY upt.toml /etc/upt/config.toml
ENV UPT_CONFIG=/etc/upt/config.toml
RUN upt cpan install FFI::Platypus
```

* A file from `--config` or `UPT_CONFIG` has to be there. It is an error if it is not, or if
  `UPT_CONFIG` is set but empty, and nothing is written there. Only the default file is made
  on first run, and if that cannot be, the defaults are used.
* Help and completions work without it.
* It does not change where the cache and the state are.
* External commands get the path of the file that is used in `UPT_CONFIG`, so if they run
  `upt`, that uses the same one.

Platform locations:

| Purpose      | Linux                              | macOS                                  | Windows                       |
|--------------|-----------------------------------|----------------------------------------|------------------------------|
| Config file  | `~/.config/upt/config.toml`       | `~/Library/Application Support/upt/`   | `%APPDATA%\upt\`             |
| Cache        | `~/.cache/upt/`                   | `~/Library/Caches/upt/`                | `%LOCALAPPDATA%\upt\`        |
| State (SQLite) | `~/.local/state/upt/upt.sqlite`  | `~/Library/Application Support/upt/`   | `%LOCALAPPDATA%\upt\`        |

(`XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, and `XDG_STATE_HOME` are honoured on
Linux.) The database is created lazily, the first time a subcommand needs it.

## License

MIT — see [LICENSE](LICENSE).
