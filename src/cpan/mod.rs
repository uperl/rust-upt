//! `upt cpan` — install, test and download distributions from CPAN by name.
//!
//! Where [`upt dist`](crate::dist) drives the build lifecycle of an *already
//! unpacked* distribution, `upt cpan` starts from a module or distribution
//! name: resolve it, download and unpack the release, then run the `dist`
//! pipeline (`pre-configure` … `install`) on it, recursively installing any
//! missing hard (`requires`) prerequisites discovered at the `pre-configure`
//! and `configure` steps.
//!
//! * `upt cpan install <SPEC>...` installs one or more modules / distributions.
//!   `--perl <name>` selects the `[perl.<name>]` config section to build with
//!   (without it, `perl.default`), the same resolution as
//!   [`upt perl exec`](crate::perl) and `upt dist`. `--no-test` installs
//!   without running the test suite first, and skips `test`-phase prerequisites.
//!   `--recommended` and `--suggested` additionally install the `recommends`
//!   and `suggests` prerequisites of every phase, recursively, as though they
//!   were `requires` (so a failure to install one is fatal); `--try-recommended`
//!   and `--try-suggested` attempt the same prerequisites but log and skip any
//!   that fail to install. `--pure-perl` builds every distribution without
//!   compiling XS (`PUREPERL_ONLY=1` / `--pureperl-only` at the configure step).
//!   A SPEC that is already current is skipped, unless `--reinstall` is given:
//!   a module when it has the version it has in the latest release, and a
//!   distribution when that whole release is known to be installed. See
//!   [`installed`]. A SPEC is taken for a module if there is one by that name,
//!   and else for a distribution; `--module` and `--dist` allow only the one.
//!   `--verbose` shows the output of the build steps on standard error while
//!   they run; the logs have it either way. The steps cannot ask for input, and are
//!   told to use their defaults, unless there is `--interactive`: see [`step::Mode`].
//!   `--smoke` is for CPAN Testers smokers, and implies `--report`: see [`SmokeArgs`].
//!   A distribution whose metadata says that it can be is installed without running its
//!   `Makefile.PL` or `Build.PL`, unless there is `--no-static-install`: see
//!   [`static_install`].
//!
//! * `upt cpan test <SPEC>...` does the same, with the same options, except that
//!   each SPEC is tested and not installed. It is always built and tested, even
//!   if it is current, so there is no `--reinstall`. Prerequisites, including
//!   those of its tests, are installed as usual, and `--no-test` is only about
//!   them. A release can be both, when one SPEC needs another: it is then built
//!   once to be tested, and once to be installed.
//!
//! * `upt cpan installdeps <SPEC>...` only installs the prerequisites of each SPEC,
//!   even if it is current. It is never built, and only configured if its metadata
//!   does not say that its prerequisites are static. The options are the same, but
//!   for `--reinstall`, and `--no-test` leaves out the SPEC's own `test`-phase
//!   prerequisites too. If one SPEC needs another, that is installed for it.
//!
//! For the three above, a SPEC can also be the path of a directory with an unpacked
//! distribution: see [`Target`]. That is built in place, whether or not its version
//! is installed already, and its prerequisites come from CPAN as always.
//! `installdeps` also takes those in a [`cpanfile`] there, or one by itself.
//!
//! A SPEC of any command but `upload` can also be the URL or the path of an archive: see
//! [`Archive`]. It is unpacked into the run directory, and then handled like a release from
//! CPAN, but never taken for one: it is not skipped, recorded or reported as that.
//!
//! * `upt cpan download <SPEC>` only downloads and unpacks the release, and prints the
//!   path of its directory. `upt cpan look <SPEC>` runs a [`shell`] there. Neither
//!   needs a perl, runs anything of the distribution's, or looks at prerequisites.
//!   `--verbose` tells on standard error how the release is found and downloaded.
//!   A SPEC cannot be a directory here, since there is nothing to download for that.
//!
//! * `upt cpan upload <TARBALL>...` uploads one or more distribution tarballs
//!   to PAUSE, the same way `cpan-upload` (from `CPAN::Uploader`) does for a
//!   local file, using credentials from `~/.pause` — none of its extra
//!   options are implemented. `--check` instead verifies those credentials
//!   against PAUSE without uploading anything; this isn't part of
//!   `cpan-upload` and relies on undocumented PAUSE server behavior rather
//!   than a documented API — see [`check_pause_credentials`].
//!
//! # Resolution
//!
//! With `cpan.source = "metacpan"` (the default) each SPEC is resolved through
//! the MetaCPAN `download_url` API and the tarball is fetched from the URL it
//! hands back.
//!
//! With `cpan.source = "mirror"` the mirror's own package index
//! (`<mirror-base-url>/modules/02packages.details.txt.gz`) is downloaded once
//! and every SPEC — including recursively-discovered prerequisites — is looked
//! up in it; the tarball is fetched from `<mirror-base-url>/authors/id/<path>`.
//! MetaCPAN is not contacted. The index carries no checksums, so downloads are
//! not verified in this mode. `mirror-base-url` may be `http(s)://`,
//! `file:///absolute/path` (a mirror on local disk or an NFS mount), or `ftp://`
//! (anonymous unless the URL carries credentials; `ftps` is not supported).
//!
//! The `[cpan]` config section (`source`, `metacpan-base-url`,
//! `mirror-base-url`) supplies the defaults; `--source`, `--metacpan-base-url`
//! and `--mirror-base-url` override them for a single `upt cpan install`
//! invocation. `upt cpan upload` doesn't fetch anything, so it has none of
//! these options.
//!
//! # Cache layout
//!
//! Everything for one run that fetches releases lands under a fresh directory
//! `<cache>/upt/cpan/<run-id>/`, where `<run-id>` is a UTC timestamp
//! (`YYYYMMDDTHHMMSSZ`, with a `-NN` suffix if two runs collide on the same
//! second) so `ls` lists runs oldest-first. On platforms with symlinks a
//! `latest` symlink in `<cache>/upt/cpan/` is pointed at the newest run (best
//! effort). Inside the run directory:
//!
//! * `install.log` — the merged raw output of every build step, for every dist.
//! * `<dist>-<version>/` — the unpacked tarball (its `Makefile.PL` / `Build.PL`
//!   sits directly in here), with an `install.log` of its own.
//!   If `upt cpan test` builds a release twice, the second one's files are named
//!   `<dist>-<version>.attempt-2`.
//! * `archives/<n>/` — the archives that were downloaded from a URL that was given. What
//!   these are called need not say what they are, or be different.
//! * `<dist>-<version>.install.log` — the original of that, which the build does
//!   not touch. The one in the build directory is restored from it after each
//!   step.
//! * `<dist>-<version>.<step>.json` — written as each step completes, with the
//!   same JSON body `upt dist <step> --json` produces.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::future::Future;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf, is_separator};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use cpan_distribution_build::{BuildTool, Dependencies, Dependency, Distribution, Perl};
use cpan_packagedetails::PackageDetails;
use metacpan_api_modern::Client;
use metacpan_api_modern::reqwest::Url;
use metacpan_api_modern::types::{DownloadUrl, Release};
use percent_encoding::percent_decode_str;
use reqwest::multipart::{Form, Part};
use reqwest::redirect::Policy;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use self::cpanfile::Cpanfile;
use self::ephemeral::{Ephemeral, Place};
use self::progress::{Again, Fix, Modules, Progress};
use self::report::Reports;
use self::shadows::{Constraints, Decision, Shadows, Wanted};
use crate::config::{CpanSource, ReportMode};

mod cpanfile;
mod ephemeral;
mod installed;
mod metadata;
mod pause;
mod progress;
mod report;
mod shadows;
mod shell;
mod static_install;
mod step;

/// `User-Agent` sent with every MetaCPAN request and tarball download.
pub(crate) const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// Where `upt cpan upload` POSTs releases, same as `cpan-upload`'s default —
/// and, like it, overridable through `CPAN_UPLOADER_UPLOAD_URI`.
const DEFAULT_PAUSE_UPLOAD_URI: &str = "https://pause.perl.org/pause/authenquery?ACTION=add_uri";

/// The `cpan` command line as a clap [`clap::Command`] named `cpan`, for
/// `upt completions`.
pub fn command() -> clap::Command {
    <Cli as clap::CommandFactory>::command().name("cpan")
}

/// Entry point for the `cpan` built-in: parse `args` with clap, then dispatch.
pub fn run(cx: &crate::Cx, args: &[String]) -> Result<i32> {
    let argv = std::iter::once(OsString::from("upt cpan")).chain(args.iter().map(OsString::from));
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        // clap prints `--help` / `--version` and usage errors itself; mirror
        // its own exit codes (0 for help/version, 2 for a usage error).
        Err(err) => {
            err.print().ok();
            return Ok(err.exit_code());
        }
    };

    let Cli { command } = cli;
    match command {
        Command::Install(args) => {
            let modes = args.smoke.modes(cx, &args.build, &args.report);
            build(
                cx,
                args.build,
                Goal::Install,
                args.reinstall,
                args.ephemeral,
                modes,
            )
        }
        Command::Test(args) => {
            let modes = args.smoke.modes(cx, &args.build, &args.report);
            build(
                cx,
                args.build,
                Goal::Test,
                false,
                EphemeralArgs::default(),
                modes,
            )
        }
        Command::Installdeps(args) => {
            // It tests nothing that it was asked for, so `cpan.smoke` is not about it.
            let modes = Modes {
                step: args.build.mode(cx.cpan.interactive),
                report: ReportMode::Off,
            };
            build(
                cx,
                args.build,
                Goal::InstallDeps,
                false,
                args.ephemeral,
                modes,
            )
        }
        Command::Upload(args) => upload(cx, args),
        Command::Download(args) => download(cx, args),
        Command::Look(args) => look(cx, args),
    }
}

/// Install, test and download distributions from CPAN by name.
#[derive(Debug, Parser)]
#[command(
    name = "upt cpan",
    version,
    about = "Install, test and download distributions from CPAN by name",
    long_about = None,
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Options that override the `[cpan]` config section for every subcommand that fetches
/// releases (`upt cpan upload` doesn't fetch anything, so it has no use for these).
#[derive(Debug, Args)]
struct CommonArgs {
    /// Where to fetch releases from, overriding `cpan.source`.
    #[arg(long, value_name = "SOURCE")]
    source: Option<SourceArg>,

    /// Base URL of the MetaCPAN API, overriding `cpan.metacpan-base-url`.
    #[arg(long, value_name = "URL")]
    metacpan_base_url: Option<String>,

    /// Base URL of the CPAN mirror, overriding `cpan.mirror-base-url`.
    #[arg(long, value_name = "URL")]
    mirror_base_url: Option<String>,
}

/// `--source` value: the CLI spelling of [`CpanSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourceArg {
    /// Resolve and download through the MetaCPAN API.
    Metacpan,
    /// Fetch from a configured CPAN mirror.
    Mirror,
}

impl From<SourceArg> for CpanSource {
    fn from(arg: SourceArg) -> Self {
        match arg {
            SourceArg::Metacpan => CpanSource::Metacpan,
            SourceArg::Mirror => CpanSource::Mirror,
        }
    }
}

/// The effective `[cpan]` settings for one invocation: the config values with
/// each `--flag` applied on top.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCpan {
    source: CpanSource,
    metacpan_base_url: String,
    mirror_base_url: String,
}

impl CommonArgs {
    /// Fold these overrides onto the `[cpan]` config section from `cx`.
    fn resolve(&self, cx: &crate::Cx) -> ResolvedCpan {
        ResolvedCpan {
            source: self.source.map_or(cx.cpan.source, CpanSource::from),
            metacpan_base_url: self
                .metacpan_base_url
                .clone()
                .unwrap_or_else(|| cx.cpan.metacpan_base_url.clone()),
            mirror_base_url: self
                .mirror_base_url
                .clone()
                .unwrap_or_else(|| cx.cpan.mirror_base_url.clone()),
        }
    }
}

// `next_display_order = None`: list subcommands alphabetically in `--help`,
// matching `upt help`.
#[derive(Debug, Subcommand)]
#[command(next_display_order = None)]
enum Command {
    /// Download and unpack the release that SPEC is in, and print the path of its
    /// directory. Nothing is configured, built or installed, and prerequisites are
    /// not looked at. The path is all there is on standard output.
    Download(FetchArgs),

    /// Download and unpack the release that SPEC is in like `download` does, and run
    /// an interactive shell in its directory: the one in `$SHELL`, or else
    /// `%COMSPEC%` on Windows and `/bin/sh` elsewhere. The directory is kept when
    /// the shell exits.
    Look(FetchArgs),

    /// Resolve each SPEC (through MetaCPAN, or the mirror's `02packages` index
    /// with `--source mirror`), download and unpack the release, and run the
    /// `dist` pipeline through `install` on it, recursively installing missing
    /// `requires` prerequisites (and `recommends` / `suggests` with
    /// `--recommended` / `--suggested`, or best-effort with `--try-recommended` /
    /// `--try-suggested`).
    Install(InstallArgs),

    /// Install the prerequisites of each SPEC, but do not build, test or install the
    /// SPEC itself. This is done even if it is already installed. It is configured
    /// only if that could change what its prerequisites are.
    ///
    /// A SPEC can also be a local `cpanfile` (e.g. `./cpanfile`), or a directory with
    /// one. That is Perl code, which is run.
    Installdeps(InstalldepsArgs),

    /// Build and test each SPEC like `install` does, but do not install it. Its
    /// prerequisites, including those of its tests, are installed. It is tested
    /// even if it is already installed.
    Test(TestArgs),

    /// Upload one or more distribution tarballs to PAUSE, using credentials
    /// from `~/.pause`, the same way `cpan-upload` does for a local file
    /// (none of its extra options are implemented). `--check` instead
    /// verifies those credentials without uploading anything.
    Upload(UploadArgs),
}

/// Arguments for `upt cpan install`.
#[derive(Debug, Args)]
struct InstallArgs {
    #[command(flatten)]
    build: BuildArgs,

    #[command(flatten)]
    ephemeral: EphemeralArgs,

    #[command(flatten)]
    report: ReportArgs,

    #[command(flatten)]
    smoke: SmokeArgs,

    /// Install each SPEC even when it is already current.
    /// Prerequisites that are already satisfied are still left alone.
    #[arg(long)]
    reinstall: bool,
}

/// Arguments for `upt cpan test`.
#[derive(Debug, Args)]
struct TestArgs {
    #[command(flatten)]
    build: BuildArgs,

    #[command(flatten)]
    report: ReportArgs,

    #[command(flatten)]
    smoke: SmokeArgs,
}

/// What to do about CPAN Testers, overriding `cpantesters.report`.
#[derive(Debug, Args)]
#[group(multiple = false)]
struct ReportArgs {
    /// Send a report to CPAN Testers about each release from CPAN that is tested,
    /// including prerequisites. It is public, and has the name and email address in the
    /// [cpantesters] section of the config. There is none for what `--no-test` is about.
    #[arg(long)]
    report: bool,

    /// Only save these reports in the run directory, to look at them, and to send them
    /// with `upt cpantesters submit`.
    #[arg(long)]
    save_report: bool,

    /// Make no reports.
    #[arg(long)]
    no_report: bool,
}

impl ReportArgs {
    /// What to do, if the config says `configured`.
    fn mode(&self, configured: ReportMode) -> ReportMode {
        if self.report {
            ReportMode::Submit
        } else if self.save_report {
            ReportMode::Save
        } else if self.no_report {
            ReportMode::Off
        } else {
            configured
        }
    }
}

/// Whether this is for CPAN Testers smoking, overriding `cpan.smoke`.
#[derive(Debug, Args)]
struct SmokeArgs {
    /// Smoke for CPAN Testers: imply --report and --non-interactive, and run the steps
    /// with `AUTOMATED_TESTING=1`, also those of prerequisites. With --save-report, the
    /// reports are only saved.
    #[arg(long, conflicts_with_all = ["no_smoke", "no_report", "interactive"])]
    smoke: bool,

    /// Do not do that, even if `cpan.smoke` is true.
    #[arg(long)]
    no_smoke: bool,
}

/// What the options and the config come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Modes {
    step: step::Mode,
    report: ReportMode,
}

impl SmokeArgs {
    /// How to run the steps, and what to report. Smoking changes what is the default for
    /// the options in `build` and `report`, so that any of these still decides.
    fn modes(&self, cx: &crate::Cx, build: &BuildArgs, report: &ReportArgs) -> Modes {
        self.modes_with(
            cx.cpan.smoke,
            cx.cpan.interactive,
            cx.cpantesters.report,
            build,
            report,
        )
    }

    fn modes_with(
        &self,
        smoke: bool,
        interactive: bool,
        configured: ReportMode,
        build: &BuildArgs,
        report: &ReportArgs,
    ) -> Modes {
        let smoke = self.smoke || (smoke && !self.no_smoke);
        let configured = match configured {
            // `--smoke` is as good as `--report`, but a config that has both `smoke` and
            // this wants both.
            ReportMode::Save if !self.smoke => ReportMode::Save,
            _ if smoke => ReportMode::Submit,
            other => other,
        };
        Modes {
            step: build.mode(interactive && !smoke).with_smoke(smoke),
            report: report.mode(configured),
        }
    }
}

/// Arguments for `upt cpan installdeps`.
#[derive(Debug, Args)]
struct InstalldepsArgs {
    #[command(flatten)]
    build: BuildArgs,

    #[command(flatten)]
    ephemeral: EphemeralArgs,
}

/// Not for `upt cpan test`, which leaves nothing that would need them less.
#[derive(Debug, Default, Args)]
struct EphemeralArgs {
    /// Only keep what is needed at runtime. What is only needed to configure, build
    /// and test something is installed into a temporary directory instead, which is
    /// removed at the end.
    #[arg(long = "ephemeral-build-deps")]
    ephemeral_build_deps: bool,

    /// Run the tests of a distribution again if it was installed temporarily, and
    /// tested, before it is built again to be kept.
    #[arg(long, requires = "ephemeral_build_deps")]
    retest_on_promotion: bool,
}

/// Arguments for `upt cpan install`, `upt cpan test` and `upt cpan installdeps`.
#[derive(Debug, Args)]
struct BuildArgs {
    #[command(flatten)]
    common: CommonArgs,

    /// The modules or distributions this is about (e.g. `JSON::PP`, `JSON-PP`), or
    /// directories with an unpacked distribution, or archives of one. The path of those
    /// has to have a `/` in it, or be `.` or `..` (e.g. `./JSON-PP`,
    /// `./JSON-PP-4.16.tar.gz`). An archive can also be an `http`, `https`, `ftp` or
    /// `file` URL.
    #[arg(value_name = "SPEC", required = true)]
    packages: Vec<String>,

    /// Name of the `[perl.<name>]` config section to build with. Without it,
    /// `perl.default` is used.
    #[arg(long, value_name = "NAME")]
    perl: Option<String>,

    /// Show the output of the configure, build, test and install steps as they
    /// run, on standard error. It is logged with or without this.
    #[arg(long, short = 'v')]
    verbose: bool,

    /// Let the configure, build, test and install steps ask for input, also those of
    /// prerequisites. This implies --verbose, to see what they ask.
    #[arg(long, conflicts_with = "non_interactive")]
    interactive: bool,

    /// Do not let the steps ask for input, but have them use their defaults: they run
    /// with `NONINTERACTIVE_TESTING=1` and `PERL_MM_USE_DEFAULT=1`, and with nothing to
    /// read. This is the default, unless `cpan.interactive` is true.
    #[arg(long = "non-interactive")]
    non_interactive: bool,

    /// Install without running the test suite first, and without installing
    /// `test`-phase prerequisites. With `upt cpan test`, this is only for
    /// prerequisites: each SPEC is still tested. With `upt cpan installdeps`, it
    /// is for those of each SPEC too.
    #[arg(long = "no-test", visible_alias = "no-tests", short = 'n')]
    no_test: bool,

    /// Also install `recommends` prerequisites, at every phase, as though they
    /// were hard `requires` — a failure to install one aborts the run.
    #[arg(long = "recommended", conflicts_with = "try_recommend")]
    recommend: bool,

    /// Also install `suggests` prerequisites, at every phase, as though they
    /// were hard `requires` — a failure to install one aborts the run.
    #[arg(long = "suggested", conflicts_with = "try_suggest")]
    suggest: bool,

    /// Attempt the `recommends` prerequisites of every phase, but on any failure
    /// log it and carry on without them.
    #[arg(long = "try-recommended")]
    try_recommend: bool,

    /// Attempt the `suggests` prerequisites of every phase, but on any failure
    /// log it and carry on without them.
    #[arg(long = "try-suggested")]
    try_suggest: bool,

    /// Build every distribution in pure Perl, without compiling XS: pass
    /// `PUREPERL_ONLY=1` to `Makefile.PL` (or `--pureperl-only` to `Build.PL`)
    /// at the configure step.
    #[arg(long = "pure-perl", visible_alias = "pureperl")]
    pure_perl: bool,

    /// Always run `Makefile.PL` or `Build.PL`. Without this, distributions with
    /// `x_static_install` in their metadata are installed without that, and without
    /// what they need for it, if they are eligible.
    #[arg(long = "no-static-install")]
    no_static_install: bool,

    /// Take each SPEC for a module, and fail if there is none by that name,
    /// rather than try it as a distribution. This is not about directories and archives.
    #[arg(long, conflicts_with = "dist")]
    module: bool,

    /// Take each SPEC for a distribution, even if there is a module by that
    /// name. This is not about directories and archives.
    #[arg(long)]
    dist: bool,
}

impl BuildArgs {
    /// How to run the steps. `configured` is `cpan.interactive`.
    fn mode(&self, configured: bool) -> step::Mode {
        let interactive = self.interactive || (configured && !self.non_interactive);
        step::Mode::new(self.verbose, interactive)
    }
}

/// Arguments for `upt cpan download` and `upt cpan look`. What is only about building
/// something is not in here, not even which perl to use.
#[derive(Debug, Args)]
struct FetchArgs {
    #[command(flatten)]
    common: CommonArgs,

    /// The module or distribution to download (e.g. `JSON::PP`, `JSON-PP`), or an
    /// archive of one: an `http`, `https`, `ftp` or `file` URL, or a path with a `/` in it
    /// (e.g. `./JSON-PP-4.16.tar.gz`).
    #[arg(value_name = "SPEC")]
    package: String,

    /// Show how the release is found, downloaded, verified and unpacked, on standard
    /// error.
    #[arg(long, short = 'v')]
    verbose: bool,

    /// Take SPEC for a module, and fail if there is none by that name, rather than
    /// try it as a distribution.
    #[arg(long, conflicts_with = "dist")]
    module: bool,

    /// Take SPEC for a distribution, even if there is a module by that name.
    #[arg(long)]
    dist: bool,
}

/// What a SPEC has to be, given `--module` and `--dist`.
fn kind(module: bool, dist: bool) -> Option<Kind> {
    match (module, dist) {
        (true, _) => Some(Kind::Module),
        (_, true) => Some(Kind::Distribution),
        _ => None,
    }
}

/// Arguments for `upt cpan upload`.
#[derive(Debug, Args)]
struct UploadArgs {
    /// Distribution tarballs to upload (e.g. `JSON-PP-4.16.tar.gz`).
    #[arg(value_name = "TARBALL", required_unless_present = "check")]
    tarballs: Vec<PathBuf>,

    /// Check that the configured PAUSE credentials are accepted, without
    /// uploading anything (no TARBALL is required, or allowed, with this).
    /// This is not something `cpan-upload` itself provides, and does not use
    /// a documented PAUSE API: it relies on the fact that every `authenquery`
    /// request requires HTTP Basic auth, so a bare GET with no `ACTION` (the
    /// PAUSE menu page) returns `200` for accepted credentials and `401`
    /// otherwise. PAUSE could change this behavior at any time without
    /// notice.
    #[arg(long, conflicts_with = "tarballs")]
    check: bool,
}

/// `upt cpan install`, `test` and `installdeps`, depending on the `goal`: set up the
/// run directory, then walk each SPEC through the build pipeline on a Tokio runtime.
fn build(
    cx: &crate::Cx,
    args: BuildArgs,
    goal: Goal,
    reinstall: bool,
    ephemeral: EphemeralArgs,
    modes: Modes,
) -> Result<i32> {
    let resolved = args.common.resolve(cx);
    // Before anything is done for one of them.
    let targets: Vec<Target> = args
        .packages
        .iter()
        .map(|spec| Target::new(spec, goal))
        .collect::<Result<_>>()?;

    let (_name, perl_config) = crate::perl::resolve_perl(cx, args.perl.as_deref())?;
    let perl = crate::perl::build_wrapper(perl_config)?;

    let run_dir = create_run_dir(cx)?;
    println!("run: {}", run_dir.display());
    let retest = ephemeral.retest_on_promotion;
    let ephemeral = ephemeral
        .ephemeral_build_deps
        .then(|| Ephemeral::create(&run_dir, &perl))
        .transpose()?;

    let prefer = match cx.dist_prefer {
        crate::config::DistPrefer::Auto => None,
        crate::config::DistPrefer::Mb => Some(BuildTool::ModuleBuild),
        crate::config::DistPrefer::Eumm => Some(BuildTool::Eumm),
    };

    let log_path = run_dir.join("install.log");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;

    runtime.block_on(async move {
        let client = metacpan_client(cx, &resolved)?;
        let kind = kind(args.module, args.dist);
        let installer = Installer {
            log_path,
            run_dir,
            perl,
            ephemeral,
            tested: Mutex::new(HashSet::new()),
            retest,
            reports: Reports::new(modes.report, &cx.cpantesters),
            prefer,
            mode: modes.step,
            no_test: args.no_test,
            recommend: args.recommend,
            suggest: args.suggest,
            try_recommend: args.try_recommend,
            try_suggest: args.try_suggest,
            pure_perl: args.pure_perl,
            no_static_install: args.no_static_install,
            goal,
            reinstall,
            releases: Releases::new(resolved, kind),
            progress: Progress::default(),
            building: Mutex::new(HashMap::new()),
            left_out: AtomicUsize::new(0),
            target: Mutex::new(None),
            enclosing: Mutex::new(Vec::new()),
        };

        for target in targets {
            match target {
                Target::Name(spec) => installer.build_spec(&client, spec).await?,
                Target::Directory(dir) => installer.build_directory(&client, &dir).await?,
                Target::Archive(archive) => installer.build_archive(&client, &archive).await?,
                Target::Cpanfile(file) => installer.install_cpanfile(&client, &file, None).await?,
            }
        }
        installer.restore(&client).await?;
        println!("logs: {}", installer.log_path.display());
        anyhow::Ok(())
    })?;

    Ok(0)
}

/// Create the directory for the files of one run, and point `latest` at it.
fn create_run_dir(cx: &crate::Cx) -> Result<PathBuf> {
    let cpan_cache = cx
        .cache_dir
        .clone()
        .context("could not determine the user cache directory")?
        .join("cpan");
    let run_dir = unique_run_dir(&cpan_cache, &utc_timestamp())
        .with_context(|| format!("creating a run directory under {}", cpan_cache.display()))?;
    link_latest(&cpan_cache, &run_dir);
    Ok(run_dir)
}

/// A client for the MetaCPAN API in the config, to look up perl itself. It always asks, so
/// that a release is found as soon as there is one.
pub(crate) fn metacpan_api(cx: &crate::Cx) -> Result<Client> {
    let http = http_client_builder()
        .build()
        .context("building the HTTP client")?;
    let client = Client::builder().http_client(http);
    let client = client.base_url(cx.cpan.metacpan_base_url.clone());
    client.build().context("building the MetaCPAN client")
}

fn metacpan_client(cx: &crate::Cx, cpan: &ResolvedCpan) -> Result<Client> {
    let http = http_client_builder()
        .build()
        .context("building the HTTP client")?;
    let mut client = Client::builder()
        .http_client(http)
        .base_url(cpan.metacpan_base_url.clone());
    if let Some(dir) = &cx.cache_dir {
        client = client.cache_dir(dir.join("metacpan"));
    }
    client.build().context("building the MetaCPAN client")
}

/// Download and unpack the one release that `args` names, and nothing else. Returns
/// the absolute path of its directory. Progress goes to standard error.
fn download_release(cx: &crate::Cx, args: FetchArgs) -> Result<PathBuf> {
    let spec = &args.package;
    let target = Target::new(spec, Goal::Install)?;
    if matches!(target, Target::Directory(_) | Target::Cpanfile(_)) {
        bail!("{spec} is a path, and not the name of a module or distribution, or an archive");
    }
    let cpan = args.common.resolve(cx);
    let run_dir = std::path::absolute(create_run_dir(cx)?)?;
    eprintln!("run: {}", run_dir.display());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    runtime.block_on(async {
        let client = metacpan_client(cx, &cpan)?;
        let mut releases = Releases::new(cpan, kind(args.module, args.dist));
        releases.verbose = args.verbose;
        let (label, dir) = match &target {
            Target::Archive(archive) => {
                let unpacked = releases
                    .unpack_archive(&client, &run_dir, archive, false)
                    .await?;
                (unpacked.label, unpacked.dir)
            }
            _ => {
                let found = releases.resolve_spec(&client, spec).await;
                let (release, _) = found.map_err(|err| {
                    let path = Path::new(spec);
                    match path.is_file() && !cpanfile::is_cpanfile(path) {
                        true => err.context(format!("for the file, use `./{spec}`")),
                        false => err,
                    }
                })?;
                let (_, dir) = releases.unpack(&client, &run_dir, &release).await?;
                (release.label(), dir)
            }
        };
        eprintln!("{label}  fetch  ok");
        Ok(dir)
    })
}

/// `upt cpan download`: print where the release is, and only that, on standard output.
fn download(cx: &crate::Cx, args: FetchArgs) -> Result<i32> {
    let dir = download_release(cx, args)?;
    // Not `display`, which is lossy.
    let mut line = dir.into_os_string().into_encoded_bytes();
    line.push(b'\n');
    std::io::stdout()
        .write_all(&line)
        .context("writing to standard output")?;
    Ok(0)
}

/// `upt cpan look`: run a shell where the release is.
fn look(cx: &crate::Cx, args: FetchArgs) -> Result<i32> {
    shell::run_in(&download_release(cx, args)?)
}

/// `upt cpan upload`: upload each tarball to PAUSE, the same way
/// `cpan-upload` (from `CPAN::Uploader`) does for a local file — none of its
/// extra options (`--dry-run`, `--user` / `--password` overrides,
/// `--directory`, `--http-proxy`, `--ignore-errors`, `--md5`, `--retries`,
/// `--retry-delay`) are implemented: credentials always come from `~/.pause`,
/// a failed upload aborts the run, and there are no retries.
fn upload(_cx: &crate::Cx, args: UploadArgs) -> Result<i32> {
    let path = pause::default_path()?;
    let credentials = pause::read(&path)
        .with_context(|| format!("loading PAUSE credentials from {}", path.display()))?;

    let http = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .context("building the HTTP client")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;

    if args.check {
        return runtime.block_on(check_pause_credentials(&http, &credentials));
    }

    runtime.block_on(async {
        for tarball in &args.tarballs {
            if !tarball.is_file() {
                eprintln!("warning: skipping non-file {}", tarball.display());
                continue;
            }
            println!("uploading {}...", tarball.display());
            upload_to_pause(&http, &credentials, tarball).await?;
            println!("{} uploaded", tarball.display());
        }
        anyhow::Ok(())
    })?;

    Ok(0)
}

/// `upt cpan upload --check`: verify the configured PAUSE credentials without
/// uploading anything.
///
/// **This uses an undocumented PAUSE behavior, not a documented API.**
/// `cpan-upload` / `CPAN::Uploader` have no equivalent — every `authenquery`
/// request requires HTTP Basic auth, so a bare GET with no `ACTION` (the
/// PAUSE menu page) returns `200` if the credentials are accepted and `401`
/// otherwise; nothing about that is a documented contract, and PAUSE could
/// change it at any time without notice.
async fn check_pause_credentials(
    http: &reqwest::Client,
    credentials: &pause::Credentials,
) -> Result<i32> {
    let user = credentials.user.to_uppercase();
    let uri = pause_authenquery_uri();

    let response = http
        .get(&uri)
        .basic_auth(&user, Some(&credentials.password))
        .send()
        .await
        .with_context(|| format!("checking credentials against {uri}"))?;

    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        bail!("PAUSE rejected the credentials for {user}");
    }
    if !status.is_success() {
        bail!(
            "checking credentials failed: HTTP {} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        );
    }

    println!("credentials for {user} are valid");
    Ok(0)
}

/// The bare `authenquery` URI (no `ACTION`) used by [`check_pause_credentials`]:
/// the same host as [`DEFAULT_PAUSE_UPLOAD_URI`], respecting
/// `CPAN_UPLOADER_UPLOAD_URI`, with its `?ACTION=...` query dropped.
fn pause_authenquery_uri() -> String {
    let upload_uri = std::env::var("CPAN_UPLOADER_UPLOAD_URI")
        .unwrap_or_else(|_| DEFAULT_PAUSE_UPLOAD_URI.to_string());
    upload_uri
        .split_once('?')
        .map_or(upload_uri.as_str(), |(base, _query)| base)
        .to_string()
}

/// POST one tarball to PAUSE's `add_uri` action: a multipart file upload with
/// HTTP Basic auth, matching the request `cpan-upload` sends for a local
/// file (PAUSE ids are case-insensitive but conventionally upper-case, and
/// `cpan-upload` upper-cases whatever it's given, so this does too).
async fn upload_to_pause(
    http: &reqwest::Client,
    credentials: &pause::Credentials,
    tarball: &Path,
) -> Result<()> {
    let user = credentials.user.to_uppercase();

    let file_name = tarball
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("{}: not a valid file name", tarball.display()))?
        .to_string();
    let bytes = fs::read(tarball).with_context(|| format!("reading {}", tarball.display()))?;
    let part = Part::bytes(bytes)
        .file_name(file_name.clone())
        .mime_str("application/octet-stream")
        .context("building the upload request")?;

    let form = Form::new()
        .text("HIDDENNAME", user.clone())
        .text("CAN_MULTIPART", "1")
        .text("pause99_add_uri_upload", file_name)
        .part("pause99_add_uri_httpupload", part)
        .text("pause99_add_uri_uri", "")
        .text(
            "SUBMIT_pause99_add_uri_httpupload",
            " Upload this file from my disk ",
        );

    let uri = std::env::var("CPAN_UPLOADER_UPLOAD_URI")
        .unwrap_or_else(|_| DEFAULT_PAUSE_UPLOAD_URI.to_string());

    let response = http
        .post(&uri)
        .basic_auth(user, Some(&credentials.password))
        .multipart(form)
        .send()
        .await
        .with_context(|| format!("uploading {} to {uri}", tarball.display()))?;

    let status = response.status();
    if !status.is_success() {
        bail!(
            "uploading {} failed: HTTP {} {}",
            tarball.display(),
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        );
    }

    Ok(())
}

/// The HTTP client that `install` uses for everything. A redirect cannot take it
/// from `https` to `http`: what a mirror serves has no checksum to verify, so the
/// connection is all that protects it.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    let policy = Policy::custom(|attempt| {
        let secure = attempt.previous().iter().any(|url| url.scheme() == "https");
        if secure && attempt.url().scheme() != "https" {
            // Not the whole URL, which can contain a password or a signature.
            let host = attempt.url().host_str().unwrap_or_default();
            let message = format!(
                "refusing an insecure redirect to {} on {host}",
                attempt.url().scheme()
            );
            return attempt.error(message);
        }
        // This limits how many there can be.
        Policy::default().redirect(attempt)
    });
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(policy)
}

fn mirror_index_url(mirror_base_url: &str) -> String {
    format!(
        "{}/modules/02packages.details.txt.gz",
        mirror_base_url.trim_end_matches('/')
    )
}

/// Fetch and parse `<mirror>/modules/02packages.details.txt.gz`.
async fn load_mirror_index(client: &Client, mirror_base_url: &str) -> Result<PackageDetails> {
    let url = mirror_index_url(mirror_base_url);
    let bytes = fetch(client.http(), &url).await?;
    PackageDetails::load_bytes(&bytes).with_context(|| format!("parsing {}", url_redact(&url)))
}

/// Fetch `url`'s bytes. `http(s)://` goes through `http`; `file://` is read
/// straight off the local filesystem; `ftp://` uses a small built-in
/// anonymous-passive FTP client. `ftps://` is not supported. No error shows what can be a
/// secret in the URL.
pub(crate) async fn fetch(http: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    if let Some(path) = file_url_path(url)? {
        return std::fs::read(&path).with_context(|| format!("reading {}", path.display()));
    }
    if url.starts_with("ftp://") {
        return fetch_ftp(url).with_context(|| format!("fetching {}", url_redact(url)));
    }
    let response = http
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("requesting {}", url_redact(url)))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{}: HTTP {}", url_redact(url), status.as_u16());
    }
    Ok(response
        .bytes()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("reading the response body of {}", url_redact(url)))?
        .to_vec())
}

/// The URL of an archive in a CPAN mirror, from its path under `authors/id/`, with
/// what does not stand for itself in every URL escaped. `+` does, but
/// `cpan.metacpan.org` answers 403 for a path that has one: its request to the storage
/// behind it then has a signature that does not match.
pub(crate) fn archive_url(mirror_base_url: &str, path: &str) -> String {
    let base = mirror_base_url.trim_end_matches('/');
    let path = path
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('?', "%3F")
        .replace('+', "%2B");
    format!("{base}/authors/id/{path}")
}

/// The local path a `file:` URL points at, or `None` for any other scheme. A
/// `file://` URL with a remote host (or one that is otherwise not a local path)
/// is an error.
pub(crate) fn file_url_path(url: &str) -> Result<Option<PathBuf>> {
    if !url.starts_with("file:") {
        return Ok(None);
    }
    let parsed = Url::parse(url).context("invalid file URL")?;
    parsed.to_file_path().map(Some).map_err(|()| {
        anyhow!(
            "{}: not a local path (use `file:///absolute/path`, not a remote host)",
            url_redact(url)
        )
    })
}

/// An `ftp://` URL broken into the parts the FTP client needs. Missing
/// credentials become anonymous.
#[derive(Debug, PartialEq, Eq)]
struct FtpUrl {
    host: String,
    port: u16,
    user: String,
    pass: String,
    path: String,
}

fn parse_ftp_url(url: &str) -> Result<FtpUrl> {
    let shown = url_redact(url);
    let parsed = Url::parse(url).context("invalid ftp URL")?;
    if parsed.scheme() != "ftp" {
        bail!("{shown}: not an ftp URL (ftps is not supported)");
    }
    // The server knows nothing of URLs.
    let decode = |what: &str, text: &str| -> Result<String> {
        let text = percent_decode_str(text)
            .decode_utf8()
            .with_context(|| format!("{shown}: the {what} is not UTF-8"))?;
        // It would be the end of the command, and the start of another.
        if text.contains(['\r', '\n', '\0']) {
            bail!("{shown}: the {what} has a line break or NUL in it");
        }
        Ok(text.into_owned())
    };
    Ok(FtpUrl {
        host: parsed
            .host_str()
            .filter(|host| !host.is_empty())
            .with_context(|| format!("{shown}: missing host"))?
            .to_string(),
        port: parsed.port().unwrap_or(21),
        user: match parsed.username() {
            "" => "anonymous".to_string(),
            name => decode("user name", name)?,
        },
        pass: decode("password", parsed.password().unwrap_or("anonymous@"))?,
        path: decode("path", parsed.path())?,
    })
}

/// Retrieve one file over plain FTP: log in (anonymously unless the URL carries
/// credentials), switch to binary, open a passive data connection, `RETR`. Just
/// enough for a CPAN mirror — no `ftps`, no active mode, no resume. The data
/// connection reuses the control connection's host (ignoring the address in the
/// `PASV` reply), which is what a NAT'd mirror needs anyway.
fn fetch_ftp(url: &str) -> Result<Vec<u8>> {
    let target = parse_ftp_url(url)?;
    let timeout = Duration::from_secs(120);

    let mut ctrl = TcpStream::connect((target.host.as_str(), target.port))
        .with_context(|| format!("connecting to ftp://{}:{}", target.host, target.port))?;
    ctrl.set_read_timeout(Some(timeout)).ok();
    ctrl.set_write_timeout(Some(timeout)).ok();
    let mut reader = BufReader::new(ctrl.try_clone().context("cloning the FTP control socket")?);

    ftp_expect(&mut reader, &[2], "greeting")?;
    ftp_cmd(
        &mut ctrl,
        &mut reader,
        &format!("USER {}", target.user),
        &[2, 3],
    )?;
    ftp_cmd(
        &mut ctrl,
        &mut reader,
        &format!("PASS {}", target.pass),
        &[2],
    )?;
    ftp_cmd(&mut ctrl, &mut reader, "TYPE I", &[2])?;

    let (_, pasv) = ftp_cmd(&mut ctrl, &mut reader, "PASV", &[2])?;
    let data_port = parse_pasv_port(&pasv)
        .with_context(|| format!("could not parse the PASV reply: {}", pasv.trim()))?;
    let mut data = TcpStream::connect((target.host.as_str(), data_port)).with_context(|| {
        format!(
            "opening the FTP data connection to {}:{data_port}",
            target.host
        )
    })?;
    data.set_read_timeout(Some(timeout)).ok();

    ftp_cmd(
        &mut ctrl,
        &mut reader,
        &format!("RETR {}", target.path),
        &[1],
    )?;
    let mut bytes = Vec::new();
    data.read_to_end(&mut bytes)
        .with_context(|| format!("reading {} over FTP", target.path))?;
    drop(data);

    ftp_expect(&mut reader, &[2], "the RETR completion reply")?;
    let _ = writeln_crlf(&mut ctrl, "QUIT");
    Ok(bytes)
}

/// Send an FTP command and require its reply's class digit is one of `want`.
fn ftp_cmd(
    ctrl: &mut TcpStream,
    reader: &mut impl BufRead,
    command: &str,
    want: &[u8],
) -> Result<(u16, String)> {
    let shown = ftp_redact(command);
    writeln_crlf(ctrl, command).with_context(|| format!("sending FTP `{shown}`"))?;
    ftp_expect(reader, want, &shown)
}

/// Read one (possibly multi-line) FTP reply and require its class digit (the
/// first of the three) is in `want`. Returns `(code, full reply text)`.
fn ftp_expect(reader: &mut impl BufRead, want: &[u8], what: &str) -> Result<(u16, String)> {
    // What the server says about a secret can have that in it.
    if what.ends_with(FTP_HIDDEN) {
        return match read_ftp_reply(reader) {
            Ok((code, text)) if want.contains(&((code / 100) as u8)) => Ok((code, text)),
            Ok((code, _)) => bail!("FTP `{what}` was rejected: {code}"),
            Err(_) => bail!("there was no valid FTP reply to `{what}`"),
        };
    }
    let (code, text) =
        read_ftp_reply(reader).with_context(|| format!("reading the FTP reply to `{what}`"))?;
    if want.contains(&((code / 100) as u8)) {
        Ok((code, text))
    } else {
        bail!("FTP `{what}` was rejected: {}", text.trim())
    }
}

fn read_ftp_reply(reader: &mut impl BufRead) -> Result<(u16, String)> {
    let mut text = String::new();
    if reader.read_line(&mut text)? == 0 {
        bail!("the FTP server closed the connection");
    }
    let code: u16 = text
        .get(..3)
        .and_then(|digits| digits.parse().ok())
        .with_context(|| format!("malformed FTP reply: {}", text.trim()))?;
    // A `-` in the 4th column opens a multi-line reply, ending at a line that
    // starts with the same code followed by a space.
    if text.as_bytes().get(3) == Some(&b'-') {
        let terminator = format!("{code} ");
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let last = line.starts_with(&terminator);
            text.push_str(&line);
            if last {
                break;
            }
        }
    }
    Ok((code, text))
}

/// The data-connection port from a `PASV` reply's `(h1,h2,h3,h4,p1,p2)` tuple.
fn parse_pasv_port(reply: &str) -> Option<u16> {
    let open = reply.find('(')?;
    let close = reply[open..].find(')')? + open;
    let nums: Vec<u32> = reply[open + 1..close]
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    match nums[..] {
        [_, _, _, _, hi, lo] => u16::try_from(hi * 256 + lo).ok(),
        _ => None,
    }
}

fn writeln_crlf(writer: &mut impl Write, line: &str) -> std::io::Result<()> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\r\n")?;
    writer.flush()
}

/// What [`ftp_redact`] has instead of a secret.
const FTP_HIDDEN: &str = " ***";

/// A command for error messages, without the password, or the user name, which can be a
/// token.
fn ftp_redact(command: &str) -> String {
    match command.split_once(' ') {
        Some(("USER", name)) if name != "anonymous" => format!("USER{FTP_HIDDEN}"),
        Some(("PASS", _)) => format!("PASS{FTP_HIDDEN}"),
        _ => command.to_string(),
    }
}

/// `url` as it can be shown: without what can be a secret. That is a user name too, since
/// some services take a token as that, and a query, which can have a signature.
pub(crate) fn url_redact(url: &str) -> String {
    // `me:secret@host` is one, with the scheme `me`.
    let url = Url::parse(url).ok().filter(|url| !url.cannot_be_a_base());
    let Some(mut url) = url else {
        // It is going to fail, but there is no telling what is in it.
        return "an invalid URL".to_string();
    };
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_password(None);
        let _ = url.set_username("***");
    }
    if url.query().is_some() {
        url.set_query(Some("***"));
    }
    if url.fragment().is_some() {
        url.set_fragment(Some("***"));
    }
    url.to_string()
}

/// Finds releases by name, and downloads them.
struct Releases {
    /// What top-level SPECs have to be (`--module`, `--dist`); `None` for a
    /// module or else a distribution.
    kind: Option<Kind>,
    mirror_base_url: String,
    /// Only to tell where it is that MetaCPAN is asked.
    metacpan_base_url: String,
    /// Where to look up names.
    source: CpanSource,
    /// The mirror's `02packages.details.txt` index, once something was looked up in
    /// it: see [`Releases::index`].
    packages: OnceLock<PackageDetails>,
    /// Tell what is done: see [`Releases::note`]. This is only for `download` and
    /// `look`. For the others, `--verbose` is about the output of the steps.
    verbose: bool,
}

/// How often something is configured, at most: see [`Installer::run_steps`].
const MAX_CONFIGURE: usize = 10;

/// How often to go through the prerequisites of something, at most, because one of them
/// replaced another: see [`Installer::install_all`].
const MAX_ROUNDS: usize = 3;

/// One `upt cpan install` run: the immutable configuration plus what was done so far (so a
/// prerequisite shared by several targets, or a dependency cycle, is not built again).
struct Installer {
    run_dir: PathBuf,
    log_path: PathBuf,
    /// The build interpreter, as it is without what is `ephemeral`.
    perl: Perl,
    /// Where to install what is not needed at runtime (`--ephemeral-build-deps`).
    ephemeral: Option<Ephemeral>,
    /// The releases, by their ID, that were installed and whose tests passed.
    tested: Mutex<HashSet<String>>,
    /// Test these again when they are installed for good (`--retest-on-promotion`).
    retest: bool,
    /// What there is to be a report about (`--report`, `--save-report`), if anything.
    reports: Option<Reports>,
    /// Build-tool preference for a dual-config distribution (`dist.prefer`);
    /// `None` means "the build library's own choice".
    prefer: Option<BuildTool>,
    /// Whether to show the output of the steps, and let them ask for input.
    mode: step::Mode,
    no_test: bool,
    /// Promote every phase's `recommends` prerequisites to install like a
    /// `requires` (`--recommended`).
    recommend: bool,
    /// Promote every phase's `suggests` prerequisites to install like a
    /// `requires` (`--suggested`).
    suggest: bool,
    /// Attempt every phase's `recommends` prerequisites, but keep going without
    /// any that fail to install (`--try-recommended`).
    try_recommend: bool,
    /// Attempt every phase's `suggests` prerequisites, but keep going without
    /// any that fail to install (`--try-suggested`).
    try_suggest: bool,
    /// Build every distribution without compiling XS, via
    /// `Distribution::with_pure_perl` (`--pure-perl`).
    pure_perl: bool,
    /// Always run the script of a distribution (`--no-static-install`).
    no_static_install: bool,
    /// What to do with top-level SPECs. Prerequisites are always installed.
    goal: Goal,
    /// Install top-level SPECs even when they are current (`--reinstall`).
    reinstall: bool,
    /// Where releases come from.
    releases: Releases,
    /// Each release, or local directory, what it was built for, and where that is. One that
    /// was tested still has to be installed if something needs it, and the other way around.
    progress: Progress,
    /// The releases that are being built right now, by their ID, with the name of the
    /// distribution: one, what needs it, and so on.
    building: Mutex<HashMap<String, String>>,
    /// How often something was left out because it is one of these, or the `target`.
    left_out: AtomicUsize,
    /// The distribution that is being handled right now, and is not to be installed.
    target: Mutex<Option<BeingHandled>>,
    /// What each of those needs at runtime that something is being installed for right now:
    /// see [`Enclosing`].
    enclosing: Mutex<Vec<Constraints>>,
}

/// A distribution that is not to be installed for what needs it.
struct BeingHandled {
    distribution: String,
    /// The release, if it is from CPAN. Another one can be needed for a module that this does
    /// not have. For one in a local directory, there is no telling, so it is any.
    id: Option<String>,
}

impl BeingHandled {
    fn local(release: &Resolved) -> Self {
        Self {
            distribution: release.distribution.clone(),
            id: None,
        }
    }

    fn is(&self, release: &Resolved) -> bool {
        match &self.id {
            Some(id) => *id == release.id(),
            None => self.distribution == release.distribution,
        }
    }
}

/// Has what something needs at runtime respected by all that is installed for it, as long as
/// this is there.
struct Enclosing<'a>(&'a Mutex<Vec<Constraints>>);

impl<'a> Enclosing<'a> {
    fn new(all: &'a Mutex<Vec<Constraints>>, constraints: Constraints) -> Self {
        all.lock().unwrap().push(constraints);
        Self(all)
    }

    /// Now it is known better. Nothing is being installed for it right now.
    fn update(&self, constraints: Constraints) {
        *self.0.lock().unwrap().last_mut().expect("it is there") = constraints;
    }
}

impl Drop for Enclosing<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().pop();
    }
}

/// What the build of something needs that is not needed at runtime, or not yet.
#[derive(Default)]
struct BuildNeeds<'a> {
    requires: Vec<&'a Dependency>,
    conflicts: Vec<&'a Dependency>,
    /// What it will need at runtime that is not to be installed before it is configured.
    later: Vec<&'a Dependency>,
}

/// What became of a prerequisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Installed {
    /// The release that the index has for it is installed. That need not have the version it
    /// takes: see [`Installer::check_installed`].
    Done,
    /// It is not there yet, because what needs it is itself built for it, or is not to be
    /// installed.
    LeftOut,
}

/// What a distribution is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Goal {
    Install,
    /// To run its tests, and not install it.
    Test,
    /// To install its prerequisites. It is not built at all.
    InstallDeps,
}

/// What a SPEC is.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// The name of a module or distribution on CPAN.
    Name(String),
    /// A local directory, as an absolute path.
    Directory(PathBuf),
    /// An archive of a distribution, wherever it is.
    Archive(Archive),
    /// A local `cpanfile`, as an absolute path.
    Cpanfile(PathBuf),
}

/// An archive that is given as such, and not found by name. Whatever it is called, or says
/// that it is, it need not be what is on CPAN as that.
#[derive(Debug, PartialEq, Eq)]
enum Archive {
    /// To be downloaded. This can have secrets in it: see [`url_redact`].
    Url(Url),
    /// A local file, as an absolute path. It is only read.
    File(PathBuf),
}

impl Archive {
    /// The one at the URL `spec`, or `None` if that is not written as a URL.
    fn from_url(spec: &str) -> Result<Option<Self>> {
        let Some((scheme, rest)) = spec.split_once(':') else {
            return Ok(None);
        };
        let scheme = scheme.to_ascii_lowercase();
        // One letter is a drive.
        let is_scheme = scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
        let is_supported = ["http", "https", "ftp", "file"].contains(&scheme.as_str());
        let has_slashes =
            rest.starts_with("//") || (scheme == "file" && rest.starts_with(is_separator));
        // A name has two colons. Something that is only almost a URL is not taken for a name
        // or path, since the errors about these show all of it, which can have a secret.
        let is_meant_as_url = match is_supported {
            true => !rest.starts_with(':'),
            false => has_slashes && scheme.len() > 1 && !scheme.contains(is_separator),
        };
        if !is_meant_as_url {
            return Ok(None);
        }
        if !is_scheme {
            bail!("a SPEC with `://` in it is not a valid URL");
        }
        if !is_supported {
            bail!("a SPEC is a `{scheme}` URL, but only http, https, ftp and file are supported");
        }
        if !has_slashes {
            bail!("a SPEC that starts with `{scheme}:` is not a valid URL: there is no `//`");
        }
        let url = Url::parse(spec)
            .with_context(|| format!("a SPEC that starts with `{scheme}:` is not a valid URL"))?;
        match file_url_path(url.as_str())? {
            Some(path) => Self::from_file(&url_redact(url.as_str()), path).map(Some),
            None => Ok(Some(Archive::Url(url))),
        }
    }

    /// The local file at the absolute `path`, which errors call `spec`.
    fn from_file(spec: &str, path: PathBuf) -> Result<Self> {
        let what = || format!("local archive {spec}");
        // Reading a pipe, for one, may never end.
        if !fs::metadata(&path).with_context(what)?.is_file() {
            bail!("{spec} is not a file");
        }
        match cpan_distribution_extractor::detect(&path) {
            Ok(_) => Ok(Archive::File(path)),
            Err(cpan_distribution_extractor::Error::UnknownFormat { .. }) => {
                bail!("{spec} is neither a directory nor an archive of a distribution")
            }
            Err(err) => Err(anyhow::Error::new(err).context(what())),
        }
    }
}

/// An [`Archive`] that is unpacked.
struct Unpacked {
    label: String,
    /// What its files in the run directory are named after.
    name: String,
    /// What its metadata says that it is, if it has any.
    release: Option<Resolved>,
    dir: PathBuf,
}

/// Whether a SPEC is written as a path and not as a name.
fn is_path(spec: &str) -> bool {
    matches!(spec, "." | "..") || spec.contains(is_separator)
}

impl Target {
    /// Tell which it is from how it is written, and not from what there is: only a
    /// path has a directory separator, or is `.` or `..`. No name does, and a
    /// directory or file never gets in the way of a name. What a path is depends on what
    /// is there.
    fn new(spec: &str, goal: Goal) -> Result<Self> {
        if let Some(archive) = Archive::from_url(spec)? {
            return Ok(Target::Archive(archive));
        }
        if !is_path(spec) {
            return Ok(Target::Name(spec.to_string()));
        }
        let is_cpanfile = cpanfile::is_cpanfile(Path::new(spec));
        let what = || match is_cpanfile {
            true => format!("local cpanfile {spec}"),
            false => format!("local directory or archive {spec}"),
        };
        let is_dir = fs::metadata(spec).with_context(what)?.is_dir();
        let path = std::path::absolute(spec).with_context(what)?;
        if is_dir {
            Ok(Target::Directory(path))
        } else if !is_cpanfile {
            Archive::from_file(spec, path).map(Target::Archive)
        } else if goal != Goal::InstallDeps {
            bail!("{spec} is a cpanfile, not a directory: that is only for `installdeps`")
        } else {
            Ok(Target::Cpanfile(path))
        }
    }
}

/// What to call something that is being built, and what it is.
struct Subject {
    /// What it is called in messages and logs.
    label: String,
    /// What its files in the run directory are called.
    name: String,
    /// The release that it is, if that is known. Without metadata, a local directory
    /// has only a label, since what the directory is called says nothing for sure. The same
    /// goes for an archive that was not found by name.
    release: Option<Resolved>,
    /// What tells it from others: see [`Resolved::id`]. It is where it is for one that is not
    /// from CPAN.
    id: String,
    /// Whether it is as it is on CPAN: it was found by name.
    is_from_cpan: bool,
    /// Where to install it, or its prerequisites if it is not to be installed.
    place: Place,
}

/// What is special about a distribution in a local directory.
struct Local {
    /// Its `cpanfile`, if the prerequisites in that are wanted and it has one.
    cpanfile: Option<PathBuf>,
}

/// What a SPEC turned out to be the name of. `Moo` could be either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Module,
    Distribution,
}

/// A resolved release, ready to download and build.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resolved {
    distribution: String,
    version: String,
    /// The URL to fetch the tarball from — MetaCPAN's download URL, or
    /// `<mirror>/authors/id/<path>` in mirror mode.
    url: String,
    /// SHA-256 of the archive when it is known (MetaCPAN mode only; the mirror
    /// index carries no checksums).
    checksum: Option<String>,
    /// File name to save the tarball under, e.g. `JSON-PP-4.16.tar.gz`.
    archive_name: String,
}

impl Resolved {
    /// `<dist>-<version>`.
    fn label(&self) -> String {
        format!("{}-{}", self.distribution, self.version)
    }

    /// What tells it from others: the path of its archive on CPAN, wherever that is from.
    /// Two authors can have a release by the same name.
    fn id(&self) -> String {
        match self.url.split_once("/authors/id/") {
            Some((_, path)) => {
                let path = path.split(['?', '#']).next().unwrap_or(path);
                percent_decode_str(path).decode_utf8_lossy().into_owned()
            }
            None => self.label(),
        }
    }
}

impl Releases {
    fn new(cpan: ResolvedCpan, kind: Option<Kind>) -> Self {
        Releases {
            kind,
            mirror_base_url: cpan.mirror_base_url,
            metacpan_base_url: cpan.metacpan_base_url,
            source: cpan.source,
            packages: OnceLock::new(),
            verbose: false,
        }
    }

    /// With `--verbose`, tell something about a `step` for `label` on standard error.
    fn note(&self, label: &str, step: &str, what: impl Display) {
        if self.verbose {
            // Not `eprintln`, since this is no reason to fail if it cannot be written.
            let _ = writeln!(std::io::stderr(), "{label}  {step}  {what}");
        }
    }

    /// The mirror's package index, or `None` when not using a mirror. It is loaded the
    /// first time that something has to be looked up, and then kept: a local
    /// directory may need nothing from the mirror.
    async fn index(&self, client: &Client) -> Result<Option<&PackageDetails>> {
        if self.source != CpanSource::Mirror {
            return Ok(None);
        }
        if let Some(index) = self.packages.get() {
            return Ok(Some(index));
        }
        let index = load_mirror_index(client, &self.mirror_base_url)
            .await
            .context("loading the mirror package index")?;
        Ok(Some(self.packages.get_or_init(|| index)))
    }

    /// The version that `module` itself has in `release`, or `None` if the source
    /// does not tell.
    async fn module_version(
        &self,
        client: &Client,
        module: &str,
        release: &Resolved,
    ) -> Option<String> {
        if let Some(index) = self.index(client).await.ok()? {
            return index.get(module)?.version().map(str::to_string);
        }
        // The version from `download_url` is that of the release.
        let file = client.module(module).await.ok()?;
        let name = release.label();
        if file.release.as_deref() != Some(name.as_str()) {
            return None;
        }
        file.module
            .into_iter()
            .find(|info| info.name.as_deref() == Some(module))?
            .version
    }

    /// Resolve a top-level SPEC: a module name or, when there is no such module, a
    /// distribution name, unless `--module` or `--dist` tells which.
    async fn resolve_spec(&self, client: &Client, spec: &str) -> Result<(Resolved, Kind)> {
        let (resolved, kind) = self.look_up_spec(client, spec).await?;
        let what = match kind {
            Kind::Module => "module",
            Kind::Distribution => "distribution",
        };
        let found = format!("found the {what} in {}", resolved.label());
        self.note(spec, "resolve", found);
        Ok((resolved, kind))
    }

    async fn look_up_spec(&self, client: &Client, spec: &str) -> Result<(Resolved, Kind)> {
        if self.source == CpanSource::Mirror {
            let url = url_redact(&mirror_index_url(&self.mirror_base_url));
            self.note(spec, "resolve", format_args!("looking in {url}"));
        }
        if let Some(index) = self.index(client).await? {
            return resolve_index_entry(index, &self.mirror_base_url, spec, self.kind);
        }
        let ask = |what: &str| {
            let url = url_redact(&self.metacpan_base_url);
            let line = format!("asking MetaCPAN for a {what} at {url}");
            self.note(spec, "resolve", line);
        };
        if self.kind != Some(Kind::Distribution) {
            ask("module");
            match client.download_url(spec).await {
                Ok(d) => return Ok((self.resolved_from_download_url(spec, &d)?, Kind::Module)),
                Err(err) if err.is_not_found() => {
                    if self.kind == Some(Kind::Module) {
                        bail!("`{spec}` is not a known module");
                    }
                }
                Err(err) => {
                    return Err(anyhow::Error::new(err).context(format!("resolving `{spec}`")));
                }
            }
        }
        ask("distribution");
        match client.release(spec).await {
            Ok(release) => {
                let resolved = self.resolved_from_release(spec, &release)?;
                Ok((resolved, Kind::Distribution))
            }
            Err(err) if err.is_not_found() => match self.kind {
                Some(_) => bail!("`{spec}` is not a known distribution"),
                None => bail!("`{spec}` is not a known module or distribution"),
            },
            Err(err) => Err(anyhow::Error::new(err).context(format!("resolving `{spec}`"))),
        }
    }

    /// Resolve a module name to its providing release.
    async fn resolve_module(&self, client: &Client, module: &str) -> Result<Resolved> {
        match self.index(client).await? {
            Some(index) => resolve_index_module(index, &self.mirror_base_url, module),
            None => {
                let d = client
                    .download_url(module)
                    .await
                    .map_err(anyhow::Error::new)?;
                self.resolved_from_download_url(module, &d)
            }
        }
    }

    fn resolved_from_download_url(&self, query: &str, d: &DownloadUrl) -> Result<Resolved> {
        let cdn = d
            .download_url
            .as_deref()
            .with_context(|| format!("MetaCPAN returned no download URL for `{query}`"))?;
        let (distribution, version) = name_and_version(
            d.distribution.as_deref(),
            d.version.as_deref(),
            d.release.as_deref(),
            query,
        )?;
        Ok(Resolved {
            archive_name: archive_name(cdn, &distribution, &version),
            url: cdn.to_string(),
            checksum: d.checksum_sha256.clone(),
            distribution,
            version,
        })
    }

    fn resolved_from_release(&self, query: &str, r: &Release) -> Result<Resolved> {
        let cdn = r
            .download_url
            .as_deref()
            .with_context(|| format!("MetaCPAN returned no download URL for `{query}`"))?;
        let (distribution, version) = name_and_version(
            r.distribution.as_deref(),
            r.version.as_deref(),
            r.name.as_deref(),
            query,
        )?;
        Ok(Resolved {
            archive_name: archive_name(cdn, &distribution, &version),
            url: cdn.to_string(),
            checksum: r.checksum_sha256.clone(),
            distribution,
            version,
        })
    }

    /// Download, verify and unpack `release` into `run_dir`. Returns what its files
    /// there are named after, and the directory it is in.
    async fn unpack(
        &self,
        client: &Client,
        run_dir: &Path,
        release: &Resolved,
    ) -> Result<(String, PathBuf)> {
        let label = release.label();
        self.note(&label, "download", url_redact(&release.url));
        let bytes = fetch(client.http(), &release.url)
            .await
            .with_context(|| format!("fetching {}", url_redact(&release.url)))?;
        self.note(&label, "download", format!("got {} bytes", bytes.len()));
        verify_sha256(&bytes, release.checksum.as_deref(), &label)?;
        if let Some(checksum) = &release.checksum {
            self.note(&label, "verify", format!("SHA-256 is {checksum}"));
        }

        let archive_path = run_dir.join(&release.archive_name);
        fs::write(&archive_path, &bytes)
            .with_context(|| format!("writing {}", archive_path.display()))?;

        // A build for the other goal, and its logs, can be there already.
        let name = free_name(run_dir, &label);
        let target = run_dir.join(&name);
        // Not directly into the run directory, for the same reason.
        let unpacking = run_dir.join(format!("{name}.unpacking"));
        let line = format!("{} to {}", archive_path.display(), target.display());
        self.note(&label, "unpack", line);
        move_dir(&extract(&archive_path, &unpacking)?, &target)?;
        let _ = fs::remove_dir(&unpacking);
        Ok((name, target))
    }

    /// Get `archive` and unpack it into `run_dir`. Only then is there something that tells
    /// what it is: its metadata or, just for what to call it, the directory in it. Metadata
    /// that is not valid is an error if it `needs_meta`, and otherwise a warning.
    async fn unpack_archive(
        &self,
        client: &Client,
        run_dir: &Path,
        archive: &Archive,
        needs_meta: bool,
    ) -> Result<Unpacked> {
        // One for each, since they can all be called the same, or like something else.
        let archives = run_dir.join("archives");
        fs::create_dir_all(&archives)
            .with_context(|| format!("creating {}", archives.display()))?;
        let mut number = 1;
        let work = loop {
            let dir = archives.join(number.to_string());
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(err) if err.kind() == ErrorKind::AlreadyExists => number += 1,
                Err(err) => {
                    return Err(err).with_context(|| format!("creating {}", dir.display()));
                }
            }
        };
        let (shown, path) = match archive {
            Archive::File(path) => (path.display().to_string(), path.clone()),
            Archive::Url(url) => {
                let shown = url_redact(url.as_str());
                self.note(&shown, "download", "without a checksum");
                let bytes = fetch(client.http(), url.as_str())
                    .await
                    .with_context(|| format!("fetching {shown}"))?;
                self.note(&shown, "download", format!("got {} bytes", bytes.len()));
                verify_sha256(&bytes, None, &shown)?;
                let path = work.join(url_file_name(url));
                fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
                (shown, path)
            }
        };
        let unpacking = work.join("unpacking");
        let extracted = extract(&path, &unpacking)?;
        let meta = match metadata::read(&extracted, metadata::META) {
            // It can be what somebody wants to look at.
            Err(err) if !needs_meta => {
                eprintln!("warning: the metadata in {shown} is not valid: {err:#}");
                None
            }
            meta => meta.with_context(|| format!("in the archive {shown}"))?,
        };
        let release = meta.as_ref().map(local_release);
        let label = match &release {
            Some(release) => release.label(),
            None => directory_label(&extracted),
        };
        let name = free_name(run_dir, &label);
        let dir = run_dir.join(&name);
        self.note(&label, "unpack", format!("{shown} to {}", dir.display()));
        move_dir(&extracted, &dir)?;
        // Nothing is left of these for a local file.
        for dir in [&unpacking, &work, &archives] {
            let _ = fs::remove_dir(dir);
        }
        Ok(Unpacked {
            label,
            name,
            release,
            dir,
        })
    }
}

/// Unpack `archive` into the new directory `into`, and return the one directory in it.
fn extract(archive: &Path, into: &Path) -> Result<PathBuf> {
    let extracted = cpan_distribution_extractor::extract(archive, into)
        .with_context(|| format!("unpacking {}", archive.display()))?;
    // It can be a link, too, to anywhere.
    let is_dir = fs::symlink_metadata(&extracted).is_ok_and(|meta| meta.is_dir());
    if !is_dir {
        bail!("{} does not have a directory in it", archive.display());
    }
    Ok(extracted)
}

fn move_dir(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).with_context(|| format!("renaming {} to {}", from.display(), to.display()))
}

/// What to save what is at `url` as. The end can matter, which is the extension. The start
/// keeps it from being the name of what is next to it, or of a device, such as `CON.zip` on
/// Windows.
fn url_file_name(url: &Url) -> String {
    let last = url.path().rsplit('/').next().unwrap_or_default();
    let name = file_name_part(&percent_decode_str(last).decode_utf8_lossy());
    // Only ASCII is left.
    let start = name.len().saturating_sub(100);
    format!("archive-{}", &name[start..])
}

impl Installer {
    /// Handle one top-level SPEC (a module *or* distribution name). One to install is skipped if it is already current, without `--reinstall`.
    fn build_spec<'a>(
        &'a self,
        client: &'a Client,
        spec: String,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            let (resolved, kind) =
                self.releases
                    .resolve_spec(client, &spec)
                    .await
                    .map_err(|err| {
                        let path = Path::new(&spec);
                        if path.is_dir() {
                            err.context(format!("for the directory, use `./{spec}`"))
                        } else if path.is_file() {
                            err.context(format!("for the file, use `./{spec}`"))
                        } else {
                            err
                        }
                    })?;
            // What this run has itself installed was reported already.
            if self.goal == Goal::Install
                && !self.reinstall
                && !(self.progress).is_done(&resolved.id(), Goal::Install, Place::Permanent)
                && let Some((why, modules)) = self.current(client, &spec, kind, &resolved).await
            {
                println!(
                    "{}-{}  install  skipped ({why})",
                    resolved.distribution, resolved.version
                );
                let (id, label) = (resolved.id(), resolved.label());
                self.progress.expect(&id, &label, Some(resolved), modules);
                return Ok(());
            }
            if self.goal != Goal::Install {
                *self.target.lock().unwrap() = Some(BeingHandled {
                    distribution: resolved.distribution.clone(),
                    id: Some(resolved.id()),
                });
            }
            let result = self
                .build_resolved(
                    client,
                    resolved.clone(),
                    self.goal,
                    Place::Permanent,
                    Again::Never,
                )
                .await;
            *self.target.lock().unwrap() = None;
            if result.is_ok() && self.goal == Goal::Install {
                let (id, label) = (resolved.id(), resolved.label());
                let mut modules = self.progress.modules(&id);
                if kind == Kind::Module {
                    modules.retain(|module, _| *module == spec);
                }
                self.progress.expect(&id, &label, Some(resolved), modules);
            }
            result
        })
    }

    /// Handle the unpacked distribution in a local directory. That is always done,
    /// since a release of the same version need not be the same.
    async fn build_directory(&self, client: &Client, dir: &Path) -> Result<()> {
        // Not the name, so as not to be taken for the release from CPAN.
        let key = fs::canonicalize(dir)
            .with_context(|| format!("local directory {}", dir.display()))?
            .display()
            .to_string();
        if !self.begin_local(&key)? {
            return Ok(());
        }
        let cpanfile = dir.join("cpanfile");
        let has_cpanfile = self.goal == Goal::InstallDeps && cpanfile.is_file();
        if has_cpanfile {
            let has = |name: &&str| dir.join(name).is_file();
            if !["Build.PL", "Makefile.PL"].iter().any(has) {
                // There is nothing to configure, but there can be metadata.
                let meta = metadata::read(dir, metadata::META)?;
                return self
                    .install_cpanfile(client, &cpanfile, meta.as_ref())
                    .await;
            }
        }
        let dist = self.open_distribution(dir, Place::Permanent)?;
        let release = dist.distribution_meta.as_ref().map(local_release);
        let label = match &release {
            Some(release) => release.label(),
            None => directory_label(dir),
        };
        println!("{label}  local  {}", dir.display());
        // Only for the logs and such: nothing by that name is made for a build.
        let name = free_name(&self.run_dir, &label);
        let local = Local {
            cpanfile: has_cpanfile.then_some(cpanfile),
        };
        // Nor is it to be replaced with the one from CPAN while it is built.
        *self.target.lock().unwrap() = release.as_ref().map(BeingHandled::local);
        let subject = Subject {
            label,
            name,
            release,
            id: key,
            is_from_cpan: false,
            place: Place::Permanent,
        };
        let result = self
            .run_steps(client, subject, dist, self.goal, Some(local))
            .await;
        *self.target.lock().unwrap() = None;
        result
    }

    /// Handle an archive that was not found by name. Like with a directory, that is always
    /// done. But it is built where it is unpacked, and what it says about itself is from
    /// when it was packed, so other than that it is handled like a release.
    async fn build_archive(&self, client: &Client, archive: &Archive) -> Result<()> {
        let key = match archive {
            Archive::Url(url) => url.to_string(),
            Archive::File(path) => fs::canonicalize(path)
                .with_context(|| format!("local archive {}", path.display()))?
                .display()
                .to_string(),
        };
        if !self.begin_local(&key)? {
            return Ok(());
        }
        let unpacked = self
            .releases
            .unpack_archive(client, &self.run_dir, archive, true)
            .await?;
        let label = unpacked.label;
        match archive {
            Archive::Url(_) => println!("{label}  fetch  ok"),
            Archive::File(path) => println!("{label}  local  {}", path.display()),
        }
        let dist = self.open_distribution(&unpacked.dir, Place::Permanent)?;
        let release = unpacked.release;
        *self.target.lock().unwrap() = release.as_ref().map(BeingHandled::local);
        let subject = Subject {
            label,
            name: unpacked.name,
            release,
            id: key,
            is_from_cpan: false,
            place: Place::Permanent,
        };
        let result = self.run_steps(client, subject, dist, self.goal, None).await;
        *self.target.lock().unwrap() = None;
        result
    }

    /// Install the prerequisites in a local `cpanfile`, and in the metadata next to it,
    /// if that is given, of something that cannot be configured.
    async fn install_cpanfile(
        &self,
        client: &Client,
        path: &Path,
        meta: Option<&cpan_distribution_meta::Meta>,
    ) -> Result<()> {
        let real =
            fs::canonicalize(path).with_context(|| format!("cpanfile {}", path.display()))?;
        if !self.begin_local(&real.display().to_string())? {
            return Ok(());
        }
        let release = meta.map(local_release);
        let label = match &release {
            Some(release) => release.label(),
            None => directory_label(path.parent().unwrap_or(path)),
        };
        println!("{label}  local  {}", path.display());
        let name = free_name(&self.run_dir, &label);
        let logs = step::Logs::create(
            &label,
            &name,
            &self.run_dir,
            &self.log_path,
            None,
            self.mode,
        )?;
        // There is nothing to configure.
        let found = self.load_cpanfile(&logs, path, false)?;
        let mut tree = found.prereqs;
        if let Some(meta) = meta {
            cpanfile::merge(&mut tree, &Dependencies::from_meta(meta));
        }
        self.leave_out_unused(&mut tree, self.goal, false);
        self.check_perl(&label, &found.perl_version, &tree, self.no_test)?;
        let place = Place::Permanent;
        let missing = self.missing(
            &self.perl,
            self.resolved_requires(&tree, self.no_test).into_iter(),
        );
        self.report(&label, "cpanfile", true, 0, &missing);
        *self.target.lock().unwrap() = release.as_ref().map(BeingHandled::local);
        let _enclosing = Enclosing::new(&self.enclosing, self.constraints(&label, &tree));
        let result = self
            .install_tree(client, &label, "cpanfile", place, &tree, self.no_test)
            .await;
        *self.target.lock().unwrap() = None;
        result?;
        self.check_installed(
            &label,
            &self.perl,
            self.resolved_requires(&tree, self.no_test),
        )?;
        self.check_conflicts(
            &label,
            &self.perl,
            applicable_conflicts(&tree, self.no_test),
        )?;
        let needed = self.resolved_requires(&tree, self.no_test);
        self.progress.need(&label, &self.perl, needed);
        Ok(())
    }

    /// Fail if a version that is installed is one of the `conflicts`.
    fn check_conflicts<'a>(
        &self,
        label: &str,
        perl: &Perl,
        conflicts: impl IntoIterator<Item = &'a Dependency>,
    ) -> Result<()> {
        let mut found = BTreeSet::new();
        for dep in conflicts {
            // That is not a module: see `check_perl`.
            if dep.module == "perl" || !satisfied(perl, dep) {
                continue;
            }
            let version = perl.module(&dep.module).and_then(|m| m.version);
            found.insert(format!(
                "{} is installed as {}",
                format_missing(std::slice::from_ref(dep)),
                version.as_deref().unwrap_or("an unknown version")
            ));
        }
        if found.is_empty() {
            return Ok(());
        }
        let found: Vec<String> = found.into_iter().collect();
        bail!(
            "{label} conflicts with what is installed: {}",
            found.join(", ")
        )
    }

    /// Run the `cpanfile` at `path`, as a step of the distribution or project that the
    /// `logs` are for. That `configures` if there is a script to do that with.
    fn load_cpanfile(&self, logs: &step::Logs, path: &Path, configures: bool) -> Result<Cpanfile> {
        let records = self.run_dir.join(format!("{}.cpanfile.records", logs.name));
        let records = std::path::absolute(&records)
            .with_context(|| format!("the path of {}", records.display()))?;
        let command = cpanfile::command(&self.perl, path, &records);
        let mut outcome = logs.run_command("cpanfile", Ok(command))?;
        let result = cpanfile::read(&records);
        let ok = outcome.status.success() && result.is_ok();
        let code = exit_code_parts(ok, outcome.status.code());
        if let Err(err) = &result
            && outcome.status.success()
        {
            // Perl had nothing to say about this one.
            let line = format!("{err:#}");
            logs.note(&line)?;
            outcome.output += &format!("{line}\n");
        }
        let prereqs = result.as_ref().ok();
        let prereqs = prereqs.map(|found| {
            let mut all = found.prereqs.clone();
            cpanfile::merge(&mut all, &found.elsewhere);
            crate::dist::resolved_prereqs_json(&all)
        });
        self.write_step_json(
            &logs.name,
            "cpanfile",
            envelope(prereqs, &outcome.output, code, ok),
        )?;
        let failed = || {
            self.report(&logs.label, "cpanfile", false, code, &[]);
            format!(
                "cpanfile failed for {} (exit {code}); see {}{}",
                logs.label,
                logs.path().display(),
                logs.mode.hint()
            )
        };
        let found = result.with_context(failed)?;
        if !ok {
            bail!(failed());
        }
        for warning in &found.warnings {
            eprintln!("warning: {}: {warning}", path.display());
        }
        // The release on CPAN need not be what these ask for, so it is no substitute.
        let describe = |deps: Vec<&Dependency>| {
            let modules: BTreeSet<&str> = deps.iter().map(|dep| dep.module.as_str()).collect();
            let each = modules.into_iter().map(|module| {
                let options: Vec<&str> = found.options[module].iter().map(String::as_str).collect();
                format!("{module} ({})", options.join(", "))
            });
            each.collect::<Vec<_>>().join(", ")
        };
        let mut elsewhere = found.elsewhere.clone();
        self.leave_out_unused(&mut elsewhere, self.goal, configures);
        let unsupported = self.resolved_requires(&elsewhere, self.no_test);
        if !unsupported.is_empty() {
            let line = format!(
                "{} says where to get these from, which is not supported: {}",
                path.display(),
                describe(unsupported)
            );
            logs.note(&line)?;
            bail!(line);
        }
        let skipped = self.resolved_optional(&elsewhere, self.no_test);
        if !skipped.is_empty() {
            eprintln!(
                "warning: {} says where to get these from, which is not supported, so they are \
                 skipped: {}",
                path.display(),
                describe(skipped)
            );
        }
        Ok(found)
    }

    /// Fail if the perl, which has the given `version`, is not one that `tree` allows. It
    /// is the one prerequisite that cannot be installed.
    fn check_perl(
        &self,
        label: &str,
        version: &str,
        tree: &Dependencies,
        no_test: bool,
    ) -> Result<()> {
        let is_in = |dep: &Dependency| crate::dist::version_satisfies(&dep.version, version);
        for dep in self.resolved_requires(tree, no_test) {
            if dep.module == "perl" && !is_in(dep) {
                bail!("{label} needs perl {}, but this is {version}", dep.version);
            }
        }
        for dep in applicable_conflicts(tree, no_test) {
            if dep.module == "perl" && is_in(dep) {
                bail!(
                    "{label} conflicts with perl {}, and this is {version}",
                    dep.version
                );
            }
        }
        Ok(())
    }

    /// Fail if one of the prerequisites `deps` is still missing after all were
    /// installed. The latest release may not have the version that it takes.
    fn check_installed<'a>(
        &self,
        label: &str,
        perl: &Perl,
        deps: impl IntoIterator<Item = &'a Dependency>,
    ) -> Result<()> {
        let missing = self.missing(perl, deps.into_iter());
        if missing.is_empty() {
            return Ok(());
        }
        let missing: Vec<String> = missing
            .iter()
            .map(|dep| {
                let wanted = format_missing(std::slice::from_ref(dep));
                match perl.module(&dep.module) {
                    None => format!("{wanted} is not installed"),
                    Some(found) => format!(
                        "{wanted} is installed as {}",
                        found.version.as_deref().unwrap_or("an unknown version")
                    ),
                }
            })
            .collect();
        bail!(
            "the prerequisites of {label} are not satisfied by the latest releases: {}",
            missing.join(", ")
        )
    }

    /// What the `tree` of something says that it needs at runtime.
    fn constraints(&self, label: &str, tree: &Dependencies) -> Constraints {
        let mut runtime = Dependencies::default();
        runtime.runtime = tree.runtime.clone();
        let requires = self.resolved_requires(&runtime, true).into_iter();
        Constraints {
            label: label.to_string(),
            requires: requires.cloned().collect(),
            conflicts: runtime.runtime.conflicts,
        }
    }

    /// Fail if what is needed to build something, `deps` without `conflicts`, and what these
    /// need in turn, is only there
    /// for a build that finds the `hidden` distributions, and not in its `view`.
    fn check_hidden<'a>(
        &self,
        label: &str,
        hidden: &BTreeSet<String>,
        view: &Perl,
        deps: impl IntoIterator<Item = &'a Dependency>,
        conflicts: impl IntoIterator<Item = &'a Dependency>,
    ) -> Result<()> {
        let Some(ephemeral) = self.ephemeral.as_ref().filter(|_| !hidden.is_empty()) else {
            return Ok(());
        };
        let all = self.perl_in(Place::Ephemeral);
        let mut problems = BTreeSet::new();
        let deps: Vec<&Dependency> = deps.into_iter().collect();
        let shadows = Shadows::new(ephemeral, &self.perl);
        let (transitive, excluded) = shadows.closure(deps.iter().copied(), Some(hidden));
        for found in excluded {
            if satisfied(view, &found.dep) && !satisfied(&all, &found.dep) {
                let dep = format_missing(std::slice::from_ref(&found.dep));
                problems.insert(format!("{} would conflict with {dep}", found.by));
            }
        }
        for needed in transitive {
            if !satisfied(view, &needed.dep) && satisfied(&all, &needed.dep) {
                let dep = format_missing(std::slice::from_ref(&needed.dep));
                problems.insert(format!(
                    "{dep}, which {} needs, would be missing",
                    needed.by
                ));
            }
        }
        for dep in self.missing(view, deps.into_iter()) {
            if satisfied(&all, &dep) {
                let dep = format_missing(std::slice::from_ref(&dep));
                problems.insert(format!("{dep} would be missing"));
            }
        }
        for dep in conflicts {
            if dep.module != "perl" && satisfied(view, dep) && !satisfied(&all, dep) {
                let dep = format_missing(std::slice::from_ref(dep));
                problems.insert(format!("it would conflict with {dep}"));
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        let hidden: Vec<&str> = hidden.iter().map(String::as_str).collect();
        let problems: Vec<String> = problems.into_iter().collect();
        bail!(
            "{label} cannot be built: what is needed at runtime, by it or by what is installed, \
             rules out the versions that were installed temporarily of {}, but without these, {}",
            hidden.join(", "),
            problems.join(", ")
        )
    }

    /// Install the prerequisites in `tree`, which were found in the `step`, and are to be
    /// in `place`, and then try the optional ones. Returns the modules that were left out
    /// because of a cycle: see [`install_dep`](Self::install_dep).
    async fn install_tree(
        &self,
        client: &Client,
        label: &str,
        step: &str,
        place: Place,
        tree: &Dependencies,
        no_test: bool,
    ) -> Result<HashSet<String>> {
        let required = self.resolved_requires(tree, no_test);
        let mut left_out = self.install_all(client, label, place, &required).await?;

        // `--try-recommended` / `--try-suggested`: attempt these, but a build
        // failure for one is logged and stepped over, not fatal.
        let optional = self.resolved_optional(tree, no_test).into_iter();
        let optional = self.missing(&self.perl_in(place), optional);
        let is_any = !optional.is_empty();
        for dep in optional {
            let module = dep.module.clone();
            if let Err(err) = self.install_dep(client, dep, place).await {
                eprintln!("{label}  {step}  skipped optional {module}: {err:#}");
            }
        }
        if is_any {
            // One of these can have replaced something that is not optional.
            left_out.extend(self.install_all(client, label, place, &required).await?);
        }
        Ok(left_out)
    }

    /// Install those of the prerequisites `deps` that are missing in `place`. Installing one
    /// can replace another, with an older release of the same distribution, so then that is
    /// installed again. It is an error if that does not come to an end. Returns the modules
    /// that were left out because of a cycle.
    async fn install_all(
        &self,
        client: &Client,
        label: &str,
        place: Place,
        deps: &[&Dependency],
    ) -> Result<HashSet<String>> {
        let mut left_out = HashSet::new();
        let mut were_there = HashSet::new();
        for round in 0.. {
            let mut lost = Vec::new();
            for (n, dep) in deps.iter().copied().enumerate() {
                if dep.module == "perl" {
                    continue;
                }
                let is_there = || satisfied(&self.perl_in(place), dep);
                if is_there() {
                    were_there.insert(n);
                    continue;
                }
                // Otherwise it is one that the index has no good version of.
                if round > 0 && !were_there.contains(&n) {
                    continue;
                }
                lost.push(dep);
                if round == MAX_ROUNDS {
                    continue;
                }
                if self.install_dep(client, dep.clone(), place).await? == Installed::LeftOut {
                    left_out.insert(dep.module.clone());
                }
                if is_there() {
                    were_there.insert(n);
                }
            }
            if lost.is_empty() {
                break;
            }
            if round == MAX_ROUNDS {
                let lost: Vec<String> = lost
                    .into_iter()
                    .map(|dep| {
                        let by = self.progress.provider(&dep.module, place);
                        let by = by.map_or(String::new(), |by| format!(" (replaced by {by})"));
                        format!("{}{by}", format_missing(std::slice::from_ref(dep)))
                    })
                    .collect();
                bail!(
                    "what {label} needs cannot all be installed, since the releases that have it \
                     replace each other: {}",
                    lost.join(", ")
                );
            }
        }
        Ok(left_out)
    }

    /// Once all is done, install again what was replaced since, and was asked for, or is needed
    /// by something that was installed. Fail if that replaces something else of that.
    async fn restore(&self, client: &Client) -> Result<()> {
        let mut tried = HashSet::new();
        loop {
            let problems = self.progress.problems(&self.perl);
            let fix = problems.iter().find_map(|problem| {
                let fix = problem.fix.as_ref()?;
                let key = match fix {
                    Fix::Release(release) => release.id(),
                    Fix::Module(dep) => format!("{} {}", dep.module, dep.version),
                };
                tried
                    .insert(key)
                    .then(|| (problem.what.clone(), fix.clone()))
            });
            let Some((what, fix)) = fix else {
                if problems.is_empty() {
                    return Ok(());
                }
                let all: Vec<String> = problems.into_iter().map(|problem| problem.what).collect();
                bail!(
                    "not all of this can be installed together: {}",
                    all.join("; ")
                );
            };
            eprintln!("note: {what}, so that is installed again");
            let place = Place::Permanent;
            match fix {
                Fix::Release(release) => {
                    let again = Again::Always;
                    self.build_resolved(client, release, Goal::Install, place, again)
                        .await?;
                }
                Fix::Module(dep) => {
                    self.install_latest(client, dep, place).await?;
                }
            }
        }
    }

    /// Why `spec`, which resolved to `release`, need not be installed, if so, and the versions
    /// of the modules that are there for it.
    async fn current(
        &self,
        client: &Client,
        spec: &str,
        kind: Kind,
        release: &Resolved,
    ) -> Option<(String, Modules)> {
        match kind {
            Kind::Module => {
                let latest = self.releases.module_version(client, spec, release).await;
                if !installed::module_is_current(&self.perl, spec, latest.as_deref(), release) {
                    return None;
                }
                let found = installed::as_searched(&self.perl).module(spec)?;
                let modules = Modules::from([(spec.to_string(), found.version)]);
                Some((format!("{spec} is up to date"), modules))
            }
            Kind::Distribution => {
                let modules = installed::current_versions(&self.perl, release)?;
                Some(("already installed".to_string(), modules))
            }
        }
    }

    /// Install the distribution that provides `dep.module`, unless it is already
    /// satisfied on the build interpreter's search path or has already been
    /// installed in this run. A distribution to test, to install only the
    /// prerequisites of, or to install from a local directory or an archive, is not installed for its own sake, or that of its prerequisites: like in any other cycle, the
    /// build goes on without, and fails if it cannot do that.
    fn install_dep<'a>(
        &'a self,
        client: &'a Client,
        dep: Dependency,
        place: Place,
    ) -> Pin<Box<dyn Future<Output = Result<Installed>> + 'a>> {
        Box::pin(async move {
            if dep.module == "perl" || satisfied(&self.perl_in(place), &dep) {
                return Ok(Installed::Done);
            }
            self.install_latest(client, dep, place).await
        })
    }

    /// The part of that for what is not satisfied, or is to be replaced anyway.
    fn install_latest<'a>(
        &'a self,
        client: &'a Client,
        dep: Dependency,
        place: Place,
    ) -> Pin<Box<dyn Future<Output = Result<Installed>> + 'a>> {
        Box::pin(async move {
            let resolved = self
                .releases
                .resolve_module(client, &dep.module)
                .await
                .with_context(|| format!("resolving prerequisite {}", dep.module))?;
            let is_target = |target: &BeingHandled| target.is(&resolved);
            if self.target.lock().unwrap().as_ref().is_some_and(is_target) {
                let why = match self.goal {
                    Goal::InstallDeps => "is only to have its prerequisites installed",
                    Goal::Test => "is being tested",
                    Goal::Install => "is being installed from a local directory or archive",
                };
                eprintln!(
                    "warning: {} is not installed, because {}-{} {why}",
                    dep.module, resolved.distribution, resolved.version
                );
                self.left_out.fetch_add(1, Ordering::Relaxed);
                return Ok(Installed::LeftOut);
            }
            if self.building.lock().unwrap().contains_key(&resolved.id()) {
                self.left_out.fetch_add(1, Ordering::Relaxed);
                return Ok(Installed::LeftOut);
            }
            let again = Again::IfReplaced(&dep.module);
            self.build_resolved(client, resolved, Goal::Install, place, again)
                .await?;
            Ok(Installed::Done)
        })
    }

    /// Have something that is built to be installed in `place` find the same as it will at
    /// runtime, for what it needs then: the `runtime` phase of `tree`. That may be satisfied
    /// by what is installed for good, but another version among what is temporary is found
    /// first, and removed later. The same goes for what that needs in turn: see [`shadows`].
    ///
    /// So a version that `tree` asks for is installed for good, too, unless something does
    /// not allow it. Others are only if the build takes them, for which it needs the
    /// prerequisites `build`. Returns the distributions to hide from the build instead.
    ///
    /// If this `is_last`, nothing else is going to be installed for it, so it is an error if
    /// something is still wrong then that only a temporary version would solve.
    async fn settle(
        &self,
        client: &Client,
        label: &str,
        place: Place,
        tree: &Dependencies,
        build: &BuildNeeds<'_>,
        is_last: bool,
    ) -> Result<BTreeSet<String>> {
        let mut hidden = BTreeSet::new();
        let Some(ephemeral) = &self.ephemeral else {
            return Ok(hidden);
        };
        if place == Place::Ephemeral {
            return Ok(hidden);
        }
        let mut runtime = Dependencies::default();
        runtime.runtime = tree.runtime.clone();
        let required = self.resolved_requires(&runtime, true);
        // One that could not be installed does not matter here.
        let optional = self.resolved_optional(&runtime, true).into_iter();
        let optional = optional.filter(|dep| satisfied(&self.perl, dep));
        let needed: Vec<(&Dependency, bool)> = (required.into_iter().map(|dep| (dep, true)))
            .chain(optional.map(|dep| (dep, false)))
            .filter(|(dep, _)| dep.module != "perl")
            .collect();
        // Those are being installed, or are not to be.
        let to_come = |name: &str| {
            let building = self.building.lock().unwrap();
            let target = self.target.lock().unwrap();
            building.values().any(|building| building == name)
                || target.as_ref().is_some_and(|t| t.distribution == name)
        };
        let mut tried = HashSet::new();
        // Each one that is installed can bring others that are temporary, and can need others
        // than the one before.
        loop {
            if ephemeral.is_empty() {
                return Ok(hidden);
            }
            let shadows = Shadows::new(ephemeral, &self.perl);
            let decision = {
                let wanted = Wanted {
                    runtime: &needed,
                    conflicts: &runtime.runtime.conflicts,
                    later: &build.later,
                    build: &build.requires,
                    build_conflicts: &build.conflicts,
                    enclosing: &self.enclosing.lock().unwrap(),
                };
                let decision = shadows.decide(&wanted, &tried, hidden.clone());
                if is_last && matches!(decision, Decision::Hide(_)) {
                    let broken = shadows.broken(label, &wanted, to_come);
                    if !broken.is_empty() {
                        bail!(
                            "{label} would not work with what is installed: {}",
                            broken.join("; ")
                        );
                    }
                }
                decision
            };
            let (distribution, dep, is_required) = match decision {
                Decision::Hide(all) => return Ok(all),
                Decision::Keep {
                    distribution,
                    dep,
                    is_required,
                } => (distribution, dep, is_required),
            };
            let module = dep.module.clone();
            tried.insert(module.clone());
            match self.install_latest(client, dep, place).await {
                Ok(_) => {
                    // The module can be in several distributions. What was installed, now or
                    // before, is not always the one that is temporary, and if it is, there can
                    // be another one. Either would still be found first.
                    let providers = ephemeral.providers();
                    let left = providers.get(&module).into_iter().flatten();
                    if !to_come(&distribution) {
                        hidden.extend(left.filter(|name| !to_come(name)).cloned());
                    }
                }
                Err(err) if is_required => return Err(err),
                Err(err) => {
                    eprintln!("{label}  configure  skipped optional {module}: {err:#}");
                    hidden.insert(distribution);
                }
            }
        }
    }

    /// Download, unpack, and run the pipeline for an already-resolved release. If this run
    /// did that before, that depends on `again`.
    async fn build_resolved(
        &self,
        client: &Client,
        resolved: Resolved,
        goal: Goal,
        place: Place,
        again: Again<'_>,
    ) -> Result<()> {
        let label = resolved.label();
        let id = resolved.id();
        let is_new = self.progress.begin(&id, goal, place, again);
        if !is_new.with_context(|| format!("building {label}"))? {
            return Ok(());
        }
        let distribution = resolved.distribution.clone();
        self.building
            .lock()
            .unwrap()
            .insert(id.clone(), distribution);
        let left_out = self.left_out.load(Ordering::Relaxed);
        let result = self
            .build_started(client, label, resolved, goal, place)
            .await;
        // Also if it failed: it can be an optional one.
        self.building.lock().unwrap().remove(&id);
        let left_out = self.left_out.load(Ordering::Relaxed) > left_out;
        self.progress.finish(&id, goal, place, &result, left_out);
        result
    }

    /// The part of that for a release that was not built before in this run.
    async fn build_started(
        &self,
        client: &Client,
        label: String,
        resolved: Resolved,
        goal: Goal,
        place: Place,
    ) -> Result<()> {
        let (name, target) = self
            .releases
            .unpack(client, &self.run_dir, &resolved)
            .await?;
        println!("{label}  fetch  ok");

        let dist = self.open_distribution(&target, place)?;
        let subject = Subject {
            label,
            name,
            id: resolved.id(),
            release: Some(resolved),
            is_from_cpan: true,
            place,
        };
        self.run_steps(client, subject, dist, goal, None).await
    }

    /// Run the pipeline for a distribution that is unpacked, as far as the `goal`
    /// needs. A `local` one is in a directory of the user's, where nothing but its own
    /// build writes.
    async fn run_steps(
        &self,
        client: &Client,
        subject: Subject,
        mut dist: Distribution,
        goal: Goal,
        local: Option<Local>,
    ) -> Result<()> {
        let Subject {
            label,
            name,
            mut release,
            id,
            is_from_cpan,
            place,
        } = subject;
        // It was built before, but only for a while, or something else has replaced it. It is
        // built again, since what is built
        // can depend on where it is installed. Whether that is worth testing is up to the user.
        let is_tested = !self.no_test
            && !self.retest
            && goal == Goal::Install
            && is_from_cpan
            && self.tested.lock().unwrap().contains(&id);
        // `--no-test` is not about what is there to be tested.
        let no_test = is_tested || (self.no_test && goal != Goal::Test);
        // Only for one that is as it is on CPAN.
        let mut testing = match goal {
            Goal::Install if no_test => None,
            Goal::Install | Goal::Test if is_from_cpan => self.begin_report(release.as_ref()),
            _ => None,
        };
        // For what only the steps need.
        let build_place = self.build_place(place);
        let mut logs = step::Logs::create(
            &label,
            &name,
            &self.run_dir,
            &self.log_path,
            local.is_none().then_some(dist.root.as_path()),
            self.mode,
        )?;

        let cpanfile = match local.as_ref().and_then(|local| local.cpanfile.as_ref()) {
            Some(path) => {
                let found = self.load_cpanfile(&logs, path, true)?;
                // Before anything is installed or run.
                let mut tree = dist.dependencies();
                cpanfile::merge(&mut tree, &found.prereqs);
                self.leave_out_unused(&mut tree, goal, true);
                self.check_perl(&label, &found.perl_version, &tree, self.no_test)?;
                // What is missing is reported along with the rest.
                self.report(&label, "cpanfile", true, 0, &[]);
                Some(found)
            }
            None => None,
        };
        let perl_version = cpanfile.as_ref().map(|found| found.perl_version.as_str());
        let cpanfile = cpanfile.as_ref().map(|found| &found.prereqs);

        // The metadata in a local directory can be older than the rest.
        let mut native = if local.is_some() || self.no_static_install {
            None
        } else {
            static_install::choose(&dist).unwrap_or_else(|why| {
                // Not a warning: this is what the script is there for.
                if let Err(err) = logs.note(&format!("{name}: no static install: {why}")) {
                    eprintln!("warning: {err:#}");
                }
                None
            })
        };

        // Configuring is all for the sake of the prerequisites if there is nothing to build,
        // so it is not done if the metadata has them and says they do not change. In a
        // local directory, that can be older than the rest.
        let meta = dist.distribution_meta.as_ref();
        let is_static = goal == Goal::InstallDeps
            && local.is_none()
            && meta.is_some_and(|meta| !meta.dynamic_config);
        // They would only be there to be removed again.
        let is_unused = is_static && self.ephemeral.is_some();

        // --- pre-configure: compute configure prerequisites, install missing.
        let pre = if native.is_some() || is_unused {
            // They are only for the script.
            Vec::new()
        } else {
            dist.execute_pre_configure()
        };
        self.write_step_json(
            &name,
            "pre-configure",
            envelope(
                Some(crate::dist::pre_configure_prereqs_json(&pre)),
                "",
                0,
                true,
            ),
        )?;
        let more = cpanfile.map_or(&[][..], |tree| &tree.configure.requires);
        let missing = self.missing(&self.perl_in(build_place), pre.iter().chain(more));
        self.report(&label, "pre-configure", true, 0, &missing);
        // What is needed at runtime as well, as far as that is known.
        let mut both = Dependencies::default();
        let mut later = Dependencies::default();
        let enclosing = Enclosing::new(&self.enclosing, Constraints::default());
        if build_place != place {
            // What is needed at runtime as well is installed for good right away, even if it is
            // there: this can write down where it is. The metadata in a local directory can be
            // older than the rest.
            let meta = match &local {
                Some(_) => Dependencies::default(),
                None => dist.dependencies(),
            };
            let configure: HashSet<&str> = pre
                .iter()
                .chain(more)
                .map(|dep| dep.module.as_str())
                .collect();
            both.runtime = meta.runtime;
            if let Some(cpanfile) = cpanfile {
                let mut runtime = Dependencies::default();
                runtime.runtime = cpanfile.runtime.clone();
                cpanfile::merge(&mut both, &runtime);
            }
            enclosing.update(self.constraints(&label, &both));
            later.runtime = both.runtime.clone();
            let is_both = |dep: &Dependency| configure.contains(dep.module.as_str());
            both.runtime.requires.retain(is_both);
            both.runtime.recommends.clear();
            both.runtime.suggests.clear();
            for dep in self.missing(&self.perl_in(place), both.runtime.requires.iter()) {
                self.install_dep(client, dep, place).await?;
            }
        }
        let needed: Vec<&Dependency> = pre.iter().chain(more).collect();
        self.install_all(client, &label, build_place, &needed)
            .await?;
        // Only the script is run before the rest is looked at. The metadata in a local directory
        // only counts for this along with a cpanfile, like below.
        let mut excluded = Vec::new();
        if native.is_none() && !is_unused {
            if local.is_none() || cpanfile.is_some() {
                excluded = dist.dependencies().configure.conflicts;
            }
            let more = cpanfile.map_or(&[][..], |tree| &tree.configure.conflicts);
            excluded.extend_from_slice(more);
        }
        let build = BuildNeeds {
            requires: pre.iter().chain(more).collect(),
            conflicts: excluded.iter().collect(),
            later: self.resolved_requires(&later, true),
        };
        let mut hidden = self
            .settle(client, &label, place, &both, &build, false)
            .await?;
        let mut view = self.refresh(place, &hidden, &mut dist, &mut native, &mut logs)?;
        self.check_hidden(&label, &hidden, &view, pre.iter().chain(more), &excluded)?;
        if let Some(cpanfile) = cpanfile {
            // Before anything is run with the wrong version. What configuring leaves need
            // not have the conflicts that are in the metadata now.
            self.check_installed(&label, &view, pre.iter().chain(more))?;
            let meta = dist.dependencies();
            let conflicts = meta.configure.conflicts.iter();
            let conflicts = conflicts.chain(&cpanfile.configure.conflicts);
            self.check_conflicts(&label, &view, conflicts)?;
        }

        // What is installed has to be what the prerequisites ask for, if there is no script
        // that would look at these, or if they are in a cpanfile.
        let is_native = native.is_some();
        let validate = |perl: &Perl, tree: &Dependencies, left_out: &HashSet<String>| {
            if is_native {
                let needed = self.resolved_requires(tree, no_test).into_iter();
                let needed = needed.filter(|dep| !left_out.contains(&dep.module));
                self.check_installed(&label, perl, needed)?;
                self.check_conflicts(&label, perl, applicable_conflicts(tree, no_test))?;
            }
            if cpanfile.is_some() {
                let needed = self.resolved_requires(tree, self.no_test);
                self.check_installed(&label, perl, needed)?;
                let conflicts = applicable_conflicts(tree, self.no_test);
                self.check_conflicts(&label, perl, conflicts)?;
            }
            anyhow::Ok(())
        };

        // --- configure.
        // It can have found something, and know where that was, that is then installed for good
        // and will only be there, or is hidden from it. So that is done again, and can have
        // other prerequisites then. Only a new one of those can make it go on.
        let mut needs = Vec::new();
        for again in 0.. {
            if again == MAX_CONFIGURE {
                bail!(
                    "{label} still finds new runtime prerequisites, or other versions of them, \
                     after it was configured {again} times"
                );
            }
            let kept = self.kept();
            let mut tree = if let Some(native) = &native {
                let mut tree = dist.dependencies();
                tree.configure = Default::default();
                // Otherwise the script would do that.
                let checked = self.check_perl(&label, native.perl_version(), &tree, no_test);
                if let Err(err) = &checked {
                    let why = format!("{err:#}");
                    self.report_wrong_perl(&mut testing, &dist, &logs, &why)
                        .await;
                }
                checked?;
                if goal != Goal::InstallDeps {
                    let outcome = logs.run_static(native, "configure")?;
                    step::prerequisites(&mut dist)?;
                    let prereqs = crate::dist::resolved_prereqs_json(&tree);
                    let finished = self.finish_step(&logs, "configure", &outcome, Some(prereqs));
                    self.report_step(&mut testing, &dist, &logs, true, "configure", &outcome)
                        .await;
                    finished?;
                }
                tree
            } else if is_static {
                dist.dependencies()
            } else {
                let outcome = logs.run(&dist, "configure")?;
                let tree = step::prerequisites(&mut dist)?;
                let prereqs = crate::dist::resolved_prereqs_json(&tree);
                let finished = self.finish_step(&logs, "configure", &outcome, Some(prereqs));
                self.report_step(&mut testing, &dist, &logs, false, "configure", &outcome)
                    .await;
                finished?;
                tree
            };
            // Without metadata, this is the first to say what is in a directory or archive. It is
            // still logged by the name it started with.
            if release.is_none()
                && let Some(mymeta) = &dist.distribution_mymeta
            {
                let found = local_release(mymeta);
                *self.target.lock().unwrap() = Some(BeingHandled::local(&found));
                release = Some(found);
            }
            if let Some(cpanfile) = cpanfile {
                cpanfile::merge(&mut tree, cpanfile);
            }
            self.leave_out_unused(&mut tree, goal, !is_static);
            let parts = self.by_place(&tree, place);
            // For the target of `installdeps`, that is what this is all about.
            needs = match goal {
                Goal::InstallDeps => self.resolved_requires(&parts[0].1, no_test),
                _ => {
                    let (_, runtime) = &parts[0];
                    let runtime = runtime.runtime.requires.iter();
                    runtime.collect()
                }
            }
            .into_iter()
            .cloned()
            .collect();
            let missing = self.missing_in(&parts, no_test);
            if is_static {
                println!("{label}  configure  skipped (static prerequisites)");
                report_missing(&label, "configure", &missing);
            } else if native.is_some() {
                println!("{label}  configure  ok (static install)");
                report_missing(&label, "configure", &missing);
            } else if again > 0 {
                println!("{label}  configure  ok (again)");
                report_missing(&label, "configure", &missing);
            } else {
                self.report(&label, "configure", true, 0, &missing);
            }
            if let Some(version) = perl_version {
                // Configuring may have added one.
                self.check_perl(&label, version, &tree, self.no_test)?;
            }
            if place == Place::Permanent {
                enclosing.update(self.constraints(&label, &tree));
            }
            let mut left_out = HashSet::new();
            for (place, tree) in &parts {
                let more = self
                    .install_tree(client, &label, "configure", *place, tree, no_test)
                    .await?;
                left_out.extend(more);
            }
            // Before more is installed for good, for something that cannot be built.
            let (first, runtime) = &parts[0];
            validate(&self.perl_in(*first), runtime, &left_out)?;

            // Nothing is run if it is static.
            let hides = match is_static {
                true => BTreeSet::new(),
                false => {
                    let rest = parts[1..].iter();
                    let mut build = BuildNeeds::default();
                    for (_, tree) in rest {
                        build.requires.extend(self.resolved_requires(tree, no_test));
                        build.conflicts.extend(applicable_conflicts(tree, no_test));
                    }
                    self.settle(client, &label, place, &tree, &build, true)
                        .await?
                }
            };
            let is_same = self.kept() == kept && hides == hidden;
            hidden = hides;
            view = self.refresh(place, &hidden, &mut dist, &mut native, &mut logs)?;
            // What was installed for good since then can be what this does not allow.
            validate(&self.perl_in(*first), runtime, &left_out)?;
            for (_, tree) in &parts[1..] {
                let needed = self.resolved_requires(tree, no_test);
                let conflicts = applicable_conflicts(tree, no_test);
                self.check_hidden(&label, &hidden, &view, needed, conflicts)?;
                validate(&view, tree, &left_out)?;
            }
            if is_same || is_static || native.is_some() {
                break;
            }
        }

        // --- build / test / install.
        let steps: &[&str] = match goal {
            Goal::InstallDeps => &[],
            Goal::Test => &["build", "test"],
            Goal::Install if no_test => &["build", "install"],
            Goal::Install => &["build", "test", "install"],
        };
        for step in steps {
            let outcome = match &native {
                Some(native) => logs.run_static(native, step)?,
                None => logs.run(&dist, step)?,
            };
            let finished = self.finish_step(&logs, step, &outcome, None);
            match (*step, place) {
                _ if finished.is_err() => {}
                ("install", Place::Ephemeral) => println!("{label}  install  ok (ephemeral)"),
                _ => self.report(&label, step, true, 0, &[]),
            }
            self.report_step(&mut testing, &dist, &logs, native.is_some(), step, &outcome)
                .await;
            finished?;
            if *step == "build" && is_tested {
                println!("{label}  test  skipped (passed before)");
            }
        }

        if goal == Goal::InstallDeps {
            self.progress.need(&label, &self.perl, &needs);
        }
        if goal != Goal::Install {
            return Ok(());
        }
        let modules = installed::built_versions(&self.perl_in(place), &dist.root);
        if place == Place::Permanent {
            self.progress.need(&label, &self.perl, &needs);
        }

        // The release is installed either way; without the record, the next run
        // just installs it again.
        let recorded = match &release {
            Some(release) => {
                installed::record(&self.perl_in(place), release, &dist.root, !is_from_cpan)
            }
            None => Err(anyhow!(
                "there is no metadata that says which distribution and version it is"
            )),
        };
        if let Err(err) = recorded {
            eprintln!("warning: could not record that {label} is installed: {err:#}");
        }
        if let (Some(ephemeral), Some(release)) = (&self.ephemeral, &release) {
            match place {
                Place::Permanent => ephemeral.keep(&release.distribution, modules.keys())?,
                Place::Ephemeral => ephemeral.add(&release.distribution)?,
            }
        }
        if !no_test {
            self.tested.lock().unwrap().insert(id.clone());
        }
        self.progress.installed(&id, &label, place, modules.clone());
        if !is_from_cpan {
            self.progress.expect(&id, &label, None, modules);
        }

        Ok(())
    }

    /// Write `<name>.<step>.json` for a step that has run, and stop the whole run if
    /// it failed.
    fn finish_step(
        &self,
        logs: &step::Logs,
        step: &str,
        outcome: &step::Outcome,
        prereqs: Option<Value>,
    ) -> Result<()> {
        let success = outcome.status.success();
        let code = exit_code_parts(success, outcome.status.code());
        self.write_step_json(
            &logs.name,
            step,
            envelope(prereqs, &outcome.output, code, success),
        )?;
        if !success {
            let label = &logs.label;
            self.report(label, step, false, code, &[]);
            bail!(
                "{step} failed for {label} (exit {code}); see {}{}",
                logs.path().display(),
                outcome.hint
            );
        }
        Ok(())
    }

    /// Whether to handle what is at `path`, in a local directory or an archive, which is so
    /// the first time.
    fn begin_local(&self, path: &str) -> Result<bool> {
        (self.progress).begin(path, self.goal, Place::Permanent, Again::Never)
    }

    /// The perl that has what counts as installed for something in `place`.
    fn perl_in(&self, place: Place) -> Cow<'_, Perl> {
        match (&self.ephemeral, place) {
            (Some(ephemeral), Place::Ephemeral) => Cow::Owned(ephemeral.perl(place)),
            _ => Cow::Borrowed(&self.perl),
        }
    }

    /// Have the steps of `dist`, which is to be installed in `place`, find what is there
    /// now, after its prerequisites were installed, but not the `hidden` distributions.
    /// Returns the perl that finds the same.
    fn refresh(
        &self,
        place: Place,
        hidden: &BTreeSet<String>,
        dist: &mut Distribution,
        native: &mut Option<static_install::StaticInstall>,
        logs: &mut step::Logs,
    ) -> Result<Perl> {
        let Some(ephemeral) = &self.ephemeral else {
            return Ok(self.perl.clone());
        };
        let (perl, bin) = ephemeral.view(place, hidden)?;
        dist.perl = perl.clone().with_current_dir(&dist.root);
        if let Some(native) = native {
            native.perl = dist.perl.clone();
        }
        logs.bin = Some(bin);
        Ok(perl)
    }

    /// How often what was temporary was installed for good.
    fn kept(&self) -> usize {
        self.ephemeral.as_ref().map_or(0, Ephemeral::number)
    }

    /// Where to install what is only needed to configure, build and test something that is
    /// installed in `place`.
    fn build_place(&self, place: Place) -> Place {
        match self.ephemeral {
            Some(_) => Place::Ephemeral,
            None => place,
        }
    }

    /// The prerequisites in the `tree` of something in `place`, by where to install them.
    fn by_place(&self, tree: &Dependencies, place: Place) -> Vec<(Place, Dependencies)> {
        let other = self.build_place(place);
        if other == place {
            return vec![(place, tree.clone())];
        }
        let mut runtime = Dependencies::default();
        runtime.runtime = tree.runtime.clone();
        let mut rest = tree.clone();
        rest.runtime = Default::default();
        // This order, so that what is in both is only installed once.
        vec![(place, runtime), (other, rest)]
    }

    /// Leave out of a `tree` what would be installed only to be removed again: nothing is
    /// built or tested for the target of `installdeps` before that, and it need not be
    /// configured either.
    fn leave_out_unused(&self, tree: &mut Dependencies, goal: Goal, configures: bool) {
        if self.ephemeral.is_some() && goal == Goal::InstallDeps {
            if !configures {
                tree.configure = Default::default();
            }
            tree.build = Default::default();
            tree.test = Default::default();
        }
    }

    /// What is missing of the prerequisites in each of the `parts`, without those that are
    /// in several of them.
    fn missing_in(&self, parts: &[(Place, Dependencies)], no_test: bool) -> Vec<Dependency> {
        let mut out: Vec<Dependency> = Vec::new();
        for (place, tree) in parts {
            let needed = self.resolved_requires(tree, no_test).into_iter();
            for dep in self.missing(&self.perl_in(*place), needed) {
                let same = |d: &Dependency| d.module == dep.module && d.version == dep.version;
                if !out.iter().any(same) {
                    out.push(dep);
                }
            }
        }
        out
    }

    /// The prerequisites from a resolved dependency tree that `upt cpan` must
    /// install (a failure is fatal): the `requires` of `configure`, `build` and
    /// `runtime` always, plus `test` unless `no_test`; and, when
    /// `--recommended` / `--suggested` are given, the `recommends` / `suggests`
    /// of those same phases alongside them.
    fn resolved_requires<'a>(&self, tree: &'a Dependencies, no_test: bool) -> Vec<&'a Dependency> {
        phase_deps(
            tree,
            no_test,
            DepKinds::required(self.recommend, self.suggest),
        )
    }

    /// The prerequisites from a resolved dependency tree that `--try-recommended`
    /// / `--try-suggested` ask `upt cpan` to attempt without letting a failure
    /// stop the run: the `recommends` / `suggests` of `configure`, `build` and
    /// `runtime`, plus `test` unless `no_test`.
    fn resolved_optional<'a>(&self, tree: &'a Dependencies, no_test: bool) -> Vec<&'a Dependency> {
        phase_deps(
            tree,
            no_test,
            DepKinds {
                requires: false,
                recommends: self.try_recommend,
                suggests: self.try_suggest,
            },
        )
    }

    /// The subset of `deps` that is not already satisfied on `perl`'s search
    /// path, de-duplicated by module name and with the `perl` marker dropped.
    fn missing<'a>(
        &self,
        perl: &Perl,
        deps: impl Iterator<Item = &'a Dependency>,
    ) -> Vec<Dependency> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for dep in deps {
            // The same module can be there with several versions, for several phases.
            if dep.module != "perl"
                && seen.insert((&dep.module, &dep.version))
                && !satisfied(perl, dep)
            {
                out.push(dep.clone());
            }
        }
        out
    }

    /// Open the unpacked distribution in `dir`, to be installed in `place`, honouring `dist.prefer` and
    /// `--pure-perl`.
    fn open_distribution(&self, dir: &Path, place: Place) -> Result<Distribution> {
        let perl = match &self.ephemeral {
            Some(ephemeral) => ephemeral.perl(place),
            None => self.perl.clone(),
        };
        let opened = match self.prefer {
            None => Distribution::new(dir, perl),
            Some(tool) => Distribution::with_preference(dir, perl, tool),
        };
        opened
            .map(|dist| dist.with_pure_perl(self.pure_perl))
            .with_context(|| format!("opening the distribution in {}", dir.display()))
    }

    /// Write `<name>.<step>.json` with the same body `upt dist <step> --json`
    /// produces.
    fn write_step_json(&self, name: &str, step: &str, body: Value) -> Result<()> {
        let path = self.run_dir.join(format!("{name}.{step}.json"));
        fs::write(&path, crate::json::to_string(&body, false))
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Print the concise stdout line(s) for a finished step: one `ok` / `FAILED`
    /// line, plus a `missing:` line naming any prerequisites still to install.
    fn report(&self, label: &str, step: &str, ok: bool, code: u8, missing: &[Dependency]) {
        if ok {
            println!("{label}  {step}  ok");
        } else {
            println!("{label}  {step}  FAILED (exit {code})");
        }
        report_missing(label, step, missing);
    }
}

/// Which prerequisite relationships to pull out of each phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DepKinds {
    requires: bool,
    recommends: bool,
    suggests: bool,
}

impl DepKinds {
    /// `requires` always, `recommends` / `suggests` only when the matching
    /// promote flag (`--recommended` / `--suggested`) is set.
    fn required(recommends: bool, suggests: bool) -> Self {
        Self {
            requires: true,
            recommends,
            suggests,
        }
    }
}

/// What `tree` says it conflicts with, in the phases that [`phase_deps`] is about.
fn applicable_conflicts(tree: &Dependencies, no_test: bool) -> Vec<&Dependency> {
    let test = (!no_test).then_some(&tree.test);
    [&tree.configure, &tree.build, &tree.runtime]
        .into_iter()
        .chain(test)
        .flat_map(|phase| &phase.conflicts)
        .collect()
}

/// The prerequisites a resolved dependency `tree` contributes to an install run:
/// the selected relationships (per `kinds`) of `configure`, `build` and
/// `runtime`, plus `test` unless `no_test`.
///
/// Within the result `requires` come first, then `recommends`, then `suggests`,
/// each in `configure` / `build` / `runtime` / `test` order — so
/// `phase_deps(tree, no_test, DepKinds::required(false, false))` is exactly the
/// old `requires`-only chain.
fn phase_deps(tree: &Dependencies, no_test: bool, kinds: DepKinds) -> Vec<&Dependency> {
    let mut phases = vec![&tree.configure, &tree.build, &tree.runtime];
    if !no_test {
        phases.push(&tree.test);
    }
    let mut out = Vec::new();
    if kinds.requires {
        for phase in &phases {
            out.extend(&phase.requires);
        }
    }
    if kinds.recommends {
        for phase in &phases {
            out.extend(&phase.recommends);
        }
    }
    if kinds.suggests {
        for phase in &phases {
            out.extend(&phase.suggests);
        }
    }
    out
}

/// Create a unique run directory `base/<stamp>`, adding a `-NN` suffix if that
/// name is taken (another `upt cpan install` in the same second). `create_dir`
/// is atomic, so racing processes each get their own.
fn unique_run_dir(base: &Path, stamp: &str) -> Result<PathBuf> {
    fs::create_dir_all(base)?;
    for n in 0..=99 {
        let name = if n == 0 {
            stamp.to_string()
        } else {
            format!("{stamp}-{n:02}")
        };
        let dir = base.join(&name);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    bail!("{stamp}: 100 run directories already exist for this second")
}

/// What to name the files of a build of the release `label` in `run_dir`: that or,
/// if there are any of an earlier build, `<label>.attempt-2` and so on. That is
/// no release's name, unlike `Foo-1.00_2`.
fn free_name(run_dir: &Path, label: &str) -> String {
    let taken = |name: &str| {
        let steps = [
            "cpanfile",
            "pre-configure",
            "configure",
            "build",
            "test",
            "install",
        ];
        ["", ".unpacking", ".install.log"]
            .map(str::to_string)
            .into_iter()
            .chain(steps.map(|step| format!(".{step}.json")))
            // Not `exists`, which is false for a broken link.
            .any(|end| fs::symlink_metadata(run_dir.join(format!("{name}{end}"))).is_ok())
    };
    let mut name = label.to_string();
    let mut attempt = 1;
    while taken(&name) {
        attempt += 1;
        name = format!("{label}.attempt-{attempt}");
    }
    name
}

/// The release that the metadata in a local directory, or an archive, says it is.
fn local_release(meta: &cpan_distribution_meta::Meta) -> Resolved {
    Resolved {
        distribution: file_name_part(&meta.name.replace("::", "-")),
        version: file_name_part(&meta.version),
        url: String::new(),
        checksum: None,
        archive_name: String::new(),
    }
}

/// What to call what is in a local directory without metadata: what the directory is
/// called. Even if that is like the name of a release, it need not be that one.
fn directory_label(dir: &Path) -> String {
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    file_name_part(&dir.file_name().unwrap_or_default().to_string_lossy())
}

/// `name` as it can be part of a file name, whatever a local distribution says it is
/// called.
fn file_name_part(name: &str) -> String {
    let ok = |c: char| c.is_ascii_alphanumeric() || "._+-".contains(c);
    let name = name.replace(|c| !ok(c), "-");
    let name = name.trim_start_matches('.');
    if name.is_empty() { "unknown" } else { name }.to_string()
}

/// Point `base/latest` at `run_dir` (by its final component, so the link stays
/// valid if the cache moves). Best effort: any failure, including another
/// process winning the race, is ignored.
fn link_latest(base: &Path, run_dir: &Path) {
    #[cfg(unix)]
    {
        let Some(name) = run_dir.file_name() else {
            return;
        };
        let tmp = base.join(format!(".latest.{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        if std::os::unix::fs::symlink(name, &tmp).is_ok() {
            // rename over the existing link is atomic on unix.
            let _ = fs::rename(&tmp, base.join("latest"));
        }
        let _ = fs::remove_file(&tmp);
    }
    #[cfg(not(unix))]
    {
        let _ = (base, run_dir);
    }
}

/// The current UTC time as `YYYYMMDDTHHMMSSZ`.
fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_utc(secs as i64)
}

/// The current time in ISO 8601 format, as `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn iso_timestamp() -> String {
    let stamp = utc_timestamp();
    let part = |from: usize, to: usize| &stamp[from..to];
    format!(
        "{}-{}-{}T{}:{}:{}Z",
        part(0, 4),
        part(4, 6),
        part(6, 8),
        part(9, 11),
        part(11, 13),
        part(13, 15)
    )
}

/// Format a Unix timestamp (seconds) as `YYYYMMDDTHHMMSSZ`.
fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

/// Convert a day count since 1970-01-01 to `(year, month, day)`, using Howard
/// Hinnant's `civil_from_days` algorithm (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    (y + i64::from(m <= 2), m, d)
}

/// Resolve a `(distribution, version)` pair from the explicit fields MetaCPAN
/// returned, falling back to splitting a `Foo-Bar-1.23` release name.
fn name_and_version(
    distribution: Option<&str>,
    version: Option<&str>,
    release: Option<&str>,
    query: &str,
) -> Result<(String, String)> {
    let split = release.and_then(split_release_name);
    let distribution = distribution
        .map(str::to_string)
        .or_else(|| split.as_ref().map(|(d, _)| d.clone()))
        .with_context(|| format!("could not determine the distribution name for `{query}`"))?;
    let version = version
        .map(str::to_string)
        .or_else(|| split.as_ref().map(|(_, v)| v.clone()))
        .with_context(|| format!("could not determine the version for `{query}`"))?;
    Ok((distribution, version))
}

/// Split a release name like `JSON-PP-4.16` into `("JSON-PP", "4.16")`. The last
/// `-`-separated segment is only taken as the version when it starts with a
/// digit, or with a `v` (`YAML-PP-v0.43.0`) or a point (`Foo-.9`) and a digit;
/// otherwise `None`.
fn split_release_name(release: &str) -> Option<(String, String)> {
    let (name, version) = release.rsplit_once('-')?;
    if crate::dist::starts_like_version(version) && !name.is_empty() {
        Some((name.to_string(), version.to_string()))
    } else {
        None
    }
}

/// The file name to save a tarball under: the last path segment of the download
/// URL (query string stripped), or `<distribution>-<version>.tar.gz` if that
/// cannot be derived.
fn archive_name(url: &str, distribution: &str, version: &str) -> String {
    url.split('?')
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .find(|s| !s.is_empty())
        .filter(|s| s.contains('.'))
        .map_or_else(
            || format!("{distribution}-{version}.tar.gz"),
            str::to_string,
        )
}

/// Strip a CPAN archive's compression/container extension:
/// `Foo-Bar-1.23.tar.gz` -> `Foo-Bar-1.23`.
fn strip_archive_ext(archive: &str) -> &str {
    for ext in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tgz", ".tbz", ".tbz2", ".txz", ".zip", ".tar",
    ] {
        if let Some(stem) = archive.strip_suffix(ext) {
            return stem;
        }
    }
    archive
}

/// The archive of the newest release of the distribution named `dist` in a
/// `02packages` index, relative to `authors/id/`. A module that later releases
/// dropped keeps pointing at the last one that had it, so there can be several.
///
/// The order of the index does not matter. What counts is the version in the name of the
/// archive, and not that of any module, first to last:
///
/// 1. how Perl compares them, where one that is not a version, such as `1.0a`, comes before
///    all that are;
/// 2. of those that are the same to Perl, such as `1.1_0` and `1.10`, one without `_` is
///    newer, since the other is a developer release;
/// 3. the path, which says nothing about which is newer, but is always the same.
fn find_distribution<'a>(index: &'a PackageDetails, dist: &str) -> Option<&'a str> {
    // There is an entry for each module, so the same path can be in here several times.
    index
        .entries()
        .filter_map(|entry| {
            let path = entry.path();
            let archive = path.rsplit('/').next()?;
            // Nearly all are of another one, so this is first.
            if !archive.starts_with(dist) {
                return None;
            }
            let (name, version) = split_release_name(strip_archive_ext(archive))?;
            (name == dist).then_some((version, path))
        })
        .max_by(|(a, a_path), (b, b_path)| {
            let is_stable = |version: &str| !version.contains('_');
            crate::dist::compare_versions(a, b)
                .then_with(|| is_stable(a).cmp(&is_stable(b)))
                .then_with(|| a_path.cmp(b_path))
        })
        .map(|(_, path)| path)
}

/// Resolve a module name against a `02packages` index.
fn resolve_index_module(
    index: &PackageDetails,
    mirror_base_url: &str,
    module: &str,
) -> Result<Resolved> {
    let entry = index
        .get(module)
        .with_context(|| format!("module `{module}` is not in the mirror package index"))?;
    resolved_from_index_path(entry.path(), mirror_base_url, module)
}

/// Resolve `query` against a `02packages` index, as a name of the given `kind`
/// or, without one, as a module or, when there is no such module, a distribution.
fn resolve_index_entry(
    index: &PackageDetails,
    mirror_base_url: &str,
    query: &str,
    kind: Option<Kind>,
) -> Result<(Resolved, Kind)> {
    let as_module = match kind {
        Some(kind) => kind == Kind::Module,
        None => index.get(query).is_some(),
    };
    if as_module {
        let resolved = resolve_index_module(index, mirror_base_url, query)?;
        return Ok((resolved, Kind::Module));
    }
    let path = find_distribution(index, query).with_context(|| match kind {
        Some(_) => format!("distribution `{query}` is not in the mirror package index"),
        None => format!("`{query}` is not in the mirror package index"),
    })?;
    let resolved = resolved_from_index_path(path, mirror_base_url, query)?;
    Ok((resolved, Kind::Distribution))
}

/// The [`Resolved`] for an archive `path` in a `02packages` index, which is
/// relative to `authors/id/`, e.g. `H/HA/HAARG/JSON-PP-4.16.tar.gz`.
fn resolved_from_index_path(path: &str, mirror_base_url: &str, query: &str) -> Result<Resolved> {
    let rel_path = path.trim_start_matches('/');
    let archive_name = rel_path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("index entry for `{query}` has no archive path"))?
        .to_string();
    let (distribution, version) =
        name_and_version(None, None, Some(strip_archive_ext(&archive_name)), query)?;

    Ok(Resolved {
        url: archive_url(mirror_base_url, rel_path),
        checksum: None,
        archive_name,
        distribution,
        version,
    })
}

/// The JSON envelope `upt dist <step> --json` emits: an optional `prereqs`
/// object, then `output`, `exit`, `success` — in that order.
fn envelope(prereqs: Option<Value>, output: &str, exit: u8, success: bool) -> Value {
    let mut map = Map::new();
    if let Some(prereqs) = prereqs {
        map.insert("prereqs".to_string(), prereqs);
    }
    map.insert("output".to_string(), Value::String(output.to_string()));
    map.insert("exit".to_string(), json!(exit));
    map.insert("success".to_string(), json!(success));
    Value::Object(map)
}

/// The exit code to record for a finished step: `0` on success, the child's code
/// (coerced into `1..=255`) on a non-zero exit, `1` when killed by a signal.
fn exit_code_parts(is_success: bool, code: Option<i32>) -> u8 {
    if is_success {
        return 0;
    }
    match code {
        Some(code) => {
            let byte = u8::try_from(code).unwrap_or(1);
            if byte == 0 { 1 } else { byte }
        }
        None => 1,
    }
}

/// Whether `dep` is already met on `perl`'s module search path. A live probe of
/// the filesystem (`perl.module`) plus the CPAN version-range check — there is
/// no persisted state to track, because the whole pipeline runs in one process.
fn satisfied(perl: &Perl, dep: &Dependency) -> bool {
    if dep.module == "perl" {
        return true;
    }
    match perl.module(&dep.module) {
        None => false,
        // Installed with a recoverable version: compare against the range.
        Some(found) => match found.version {
            Some(version) => crate::dist::version_satisfies(&dep.version, &version),
            // Installed but no version in the source: only an "any version"
            // requirement is satisfied.
            None => crate::dist::version_satisfies(&dep.version, ""),
        },
    }
}

/// Verify `bytes` against `expected` (hex SHA-256, case-insensitive). A missing
/// digest is a warning, not an error — matching `upt metacpan download` only in
/// spirit, since here we still proceed.
fn verify_sha256(bytes: &[u8], expected: Option<&str>, label: &str) -> Result<()> {
    let Some(expected) = expected else {
        eprintln!("warning: no SHA-256 for {label}; skipping checksum verification");
        return Ok(());
    };
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = hex::encode(hasher.finalize());
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        bail!("checksum mismatch for {label}: expected {expected}, got {actual}")
    }
}

/// List the prerequisites that `step` found missing, if any.
fn report_missing(label: &str, step: &str, missing: &[Dependency]) {
    if !missing.is_empty() {
        println!("{label}  {step}  missing: {}", format_missing(missing));
    }
}

/// Render a missing-prerequisite list as `Foo::Bar (>= 1.0), Baz` — the version
/// is shown only when it is an actual constraint (not `0` / empty).
fn format_missing(missing: &[Dependency]) -> String {
    missing
        .iter()
        .map(|d| {
            let v = d.version.trim();
            if v.is_empty() || v == "0" {
                d.module.clone()
            } else {
                format!("{} ({v})", d.module)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use cpan_distribution_build::PhaseDependencies;
    use std::sync::Arc;

    fn parse(args: &[&str]) -> Cli {
        let argv: Vec<&str> = std::iter::once("upt cpan")
            .chain(args.iter().copied())
            .collect();
        Cli::try_parse_from(argv).unwrap()
    }

    /// The arguments of `install`, except for what only that has.
    fn install_args(args: &[&str]) -> BuildArgs {
        match parse(args).command {
            Command::Install(args) => args.build,
            other => panic!("expected an `install` command, not {other:?}"),
        }
    }

    /// Serves one response after another, to one connection each, and returns the
    /// server's port. With a TLS configuration, it speaks HTTPS.
    fn serve(tls: Option<Arc<rustls::ServerConfig>>, responses: Vec<String>) -> u16 {
        fn answer(stream: impl Read + Write, response: &str) {
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            // The request ends with an empty line. A client can also give up.
            while stream.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = stream.get_mut().write_all(response.as_bytes());
            let _ = stream.get_mut().flush();
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for response in responses {
                let (tcp, _) = listener.accept().unwrap();
                match &tls {
                    Some(config) => {
                        let tls = rustls::ServerConnection::new(config.clone()).unwrap();
                        answer(rustls::StreamOwned::new(tls, tcp), &response);
                    }
                    None => answer(tcp, &response),
                }
            }
        });
        port
    }

    fn redirect(url: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    const FOUND: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";

    #[tokio::test]
    async fn https_is_not_redirected_to_http() {
        let certified = rcgen::generate_simple_self_signed(["localhost".to_string()]).unwrap();
        let der = certified.cert.der().clone();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], key)
            .unwrap();
        let tls = Some(Arc::new(tls));
        let http = http_client_builder()
            .add_root_certificate(reqwest::Certificate::from_der(&der).unwrap())
            .build()
            .unwrap();
        let client = Client::builder().http_client(http).build().unwrap();

        let plain = serve(None, vec![FOUND.to_string()]);
        let secret = "user:hush@127.0.0.1";
        let insecure = redirect(&format!("http://{secret}:{plain}/hush?sig=hush#hush"));
        let port = serve(tls.clone(), vec![insecure.clone()]);
        let direct = fetch(client.http(), &format!("https://localhost:{port}/x")).await;
        let err = format!("{:#}", direct.unwrap_err());
        assert!(
            err.contains("refusing an insecure redirect to http on 127.0.0.1"),
            "{err}"
        );
        assert!(!err.contains("hush"), "{err}");

        // Archives are fetched like that, and so is the index.
        let port = serve(tls.clone(), vec![insecure.clone()]);
        let index = load_mirror_index(&client, &format!("https://localhost:{port}/")).await;
        let err = format!("{:#}", index.err().unwrap());
        assert!(err.contains("refusing an insecure redirect"), "{err}");

        // Nor after another redirect.
        let first = serve(tls.clone(), vec![insecure]);
        let port = serve(
            tls.clone(),
            vec![redirect(&format!("https://localhost:{first}/x"))],
        );
        let indirect = fetch(client.http(), &format!("https://localhost:{port}/x")).await;
        let err = format!("{:#}", indirect.unwrap_err());
        assert!(
            err.contains("refusing an insecure redirect to http on 127.0.0.1"),
            "{err}"
        );
        assert!(!err.contains("hush"), "{err}");

        // Nor does any other error show where a redirect led.
        let cut = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhe";
        for response in ["", cut] {
            let last = serve(tls.clone(), vec![response.to_string()]);
            let next = redirect(&format!("https://localhost:{last}/hush?sig=hush"));
            let port = serve(tls.clone(), vec![next]);
            let failed = fetch(client.http(), &format!("https://localhost:{port}/x")).await;
            let err = format!("{:#}", failed.unwrap_err());
            assert!(!err.contains("hush"), "{err}");
        }

        // Other redirects still work, such as to a download server or to https.
        let last = serve(tls.clone(), vec![FOUND.to_string()]);
        let port = serve(tls, vec![redirect(&format!("https://localhost:{last}/x"))]);
        let url = format!("https://localhost:{port}/x");
        assert_eq!(fetch(client.http(), &url).await.unwrap(), b"hello");
        let port = serve(None, vec![redirect(&format!("http://127.0.0.1:{plain}/x"))]);
        let url = format!("http://127.0.0.1:{port}/x");
        assert_eq!(fetch(client.http(), &url).await.unwrap(), b"hello");
    }

    fn dep(module: &str, version: &str) -> Dependency {
        Dependency {
            module: module.to_string(),
            version: version.to_string(),
        }
    }

    // -- CLI ----------------------------------------------------------------

    #[test]
    fn install_takes_one_or_more_specs() {
        let args = install_args(&["install", "JSON::PP", "Moo"]);
        assert_eq!(args.packages, ["JSON::PP", "Moo"]);
        assert_eq!(args.perl, None);
        assert!(!args.no_test);
    }

    #[test]
    fn install_accepts_perl_and_no_test_flags() {
        let args = install_args(&["install", "--perl", "dev", "-n", "JSON::PP"]);
        assert_eq!(args.perl.as_deref(), Some("dev"));
        assert!(args.no_test);
        // `--no-tests` is accepted as an alias.
        assert!(install_args(&["install", "--no-tests", "JSON::PP"]).no_test);
    }

    #[test]
    fn install_requires_at_least_one_spec() {
        assert!(Cli::try_parse_from(["upt cpan", "install"]).is_err());
    }

    #[test]
    fn install_accepts_recommended_and_suggested_flags() {
        let args = install_args(&["install", "JSON::PP"]);
        assert!(!args.recommend && !args.suggest && !args.try_recommend && !args.try_suggest);

        let args = install_args(&["install", "--recommended", "--suggested", "JSON::PP"]);
        assert!(args.recommend && args.suggest);

        let args = install_args(&[
            "install",
            "--try-recommended",
            "--try-suggested",
            "JSON::PP",
        ]);
        assert!(args.try_recommend && args.try_suggest);

        // `--recommended` and `--try-recommended` (likewise for suggested) are
        // mutually exclusive.
        assert!(
            Cli::try_parse_from([
                "upt cpan",
                "install",
                "--recommended",
                "--try-recommended",
                "JSON::PP",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "upt cpan",
                "install",
                "--suggested",
                "--try-suggested",
                "JSON::PP",
            ])
            .is_err()
        );
    }

    #[test]
    fn install_accepts_the_pure_perl_flag() {
        assert!(!install_args(&["install", "JSON::PP"]).pure_perl);
        assert!(install_args(&["install", "--pure-perl", "JSON::PP"]).pure_perl);
        // `--pureperl` is accepted as an alias.
        assert!(install_args(&["install", "--pureperl", "JSON::PP"]).pure_perl);
    }

    #[test]
    fn install_accepts_the_verbose_flag() {
        assert!(!install_args(&["install", "Moo"]).verbose);
        assert!(install_args(&["install", "-v", "Moo"]).verbose);
        assert!(install_args(&["install", "--verbose", "Moo"]).verbose);
    }

    #[test]
    fn the_command_line_decides_about_interactivity_before_the_config() {
        let mode = step::Mode::new;
        for (flags, by_default, configured) in [
            (&[][..], mode(false, false), mode(true, true)),
            (&["-v"], mode(true, false), mode(true, true)),
            (&["--interactive"], mode(true, true), mode(true, true)),
            (
                &["--non-interactive"],
                mode(false, false),
                mode(false, false),
            ),
            (
                &["--non-interactive", "-v"],
                mode(true, false),
                mode(true, false),
            ),
        ] {
            let args = install_args(&[&["install", "Moo"], flags].concat());
            assert_eq!(args.mode(false), by_default, "{flags:?}");
            assert_eq!(args.mode(true), configured, "{flags:?}");
        }
        // It cannot be asked for what cannot be seen.
        assert_eq!(mode(false, true), mode(true, true));

        let both = ["--interactive", "--non-interactive"];
        for command in ["install", "test", "installdeps"] {
            let argv = [&["upt cpan", command, "Moo"], &both[..]].concat();
            let err = Cli::try_parse_from(argv).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        for (command, flag) in ["download", "look", "upload"]
            .iter()
            .flat_map(|command| both.map(|flag| (command, flag)))
        {
            let err = Cli::try_parse_from(["upt cpan", command, "Moo", flag]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn only_install_accepts_the_reinstall_flag() {
        for (argv, expected) in [
            (&["install", "Moo"][..], false),
            (&["install", "--reinstall", "Moo"], true),
        ] {
            let Command::Install(args) = parse(argv).command else {
                panic!("expected an `install` command");
            };
            assert_eq!(args.reinstall, expected);
        }
        for command in ["test", "installdeps", "upload"] {
            let argv = ["upt cpan", command, "--reinstall", "Moo"];
            let err = Cli::try_parse_from(argv).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn the_command_line_decides_about_reports_before_the_config() {
        use ReportMode::{Off, Save, Submit};
        for command in ["install", "test"] {
            for (option, expected) in [
                (None, None),
                (Some("--report"), Some(Submit)),
                (Some("--save-report"), Some(Save)),
                (Some("--no-report"), Some(Off)),
            ] {
                let argv: Vec<&str> = [command].into_iter().chain(option).chain(["Moo"]).collect();
                let args = match parse(&argv).command {
                    Command::Install(args) => args.report,
                    Command::Test(args) => args.report,
                    other => panic!("{other:?}"),
                };
                for configured in [Off, Submit, Save] {
                    assert_eq!(args.mode(configured), expected.unwrap_or(configured));
                }
            }
            for both in [
                ["--report", "--save-report"],
                ["--report", "--no-report"],
                ["--save-report", "--no-report"],
            ] {
                let argv = ["upt cpan", command, both[0], both[1], "Moo"];
                let err = Cli::try_parse_from(argv).unwrap_err();
                assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
            }
        }
        let err = Cli::try_parse_from(["upt cpan", "installdeps", "--report", "Moo"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn smoking_changes_the_defaults_of_other_options() {
        use ReportMode::{Off, Save, Submit};
        let quiet = step::Mode::new(false, false);
        let asks = step::Mode::new(false, true);
        for command in ["install", "test"] {
            let modes = |flags: &[&str], smoke, interactive, report| {
                let argv = [&[command, "Moo"], flags].concat();
                let (args, build, reports) = match parse(&argv).command {
                    Command::Install(args) => (args.smoke, args.build, args.report),
                    Command::Test(args) => (args.smoke, args.build, args.report),
                    other => panic!("{other:?}"),
                };
                let modes = args.modes_with(smoke, interactive, report, &build, &reports);
                (modes.step, modes.report)
            };
            let smokes = quiet.with_smoke(true);
            // The option goes before all of the config.
            for configured in [Off, Submit, Save] {
                for (smoke, interactive) in [(false, false), (false, true), (true, true)] {
                    let found = modes(&["--smoke"], smoke, interactive, configured);
                    assert_eq!(found, (smokes, Submit));
                }
                // Without it, or with the other, there is nothing new.
                let found = modes(&[], false, true, configured);
                assert_eq!(found, (asks, configured));
                let found = modes(&["--no-smoke"], true, true, configured);
                assert_eq!(found, (asks, configured));
            }
            for (flags, smoke, configured, expected) in [
                (
                    &["--smoke", "--save-report"][..],
                    false,
                    Off,
                    (smokes, Save),
                ),
                (&["--smoke", "--report"], false, Off, (smokes, Submit)),
                (
                    &["--smoke", "--non-interactive"],
                    false,
                    Off,
                    (smokes, Submit),
                ),
                // The config has it.
                (&[], true, Off, (smokes, Submit)),
                (&[], true, Submit, (smokes, Submit)),
                (&[], true, Save, (smokes, Save)),
                (&["--report"], true, Save, (smokes, Submit)),
                (&["--save-report"], true, Off, (smokes, Save)),
                (&["--no-report"], true, Submit, (smokes, Off)),
                (
                    &["--interactive"],
                    true,
                    Off,
                    (asks.with_smoke(true), Submit),
                ),
                // One does not imply another.
                (&["--report"], false, Off, (quiet, Submit)),
                (&["--non-interactive"], false, Off, (quiet, Off)),
            ] {
                assert_eq!(
                    modes(flags, smoke, false, configured),
                    expected,
                    "{flags:?}"
                );
            }
            for other in ["--no-smoke", "--no-report", "--interactive"] {
                for both in [["--smoke", other], [other, "--smoke"]] {
                    let argv = ["upt cpan", command, both[0], both[1], "Moo"];
                    let err = Cli::try_parse_from(argv).unwrap_err();
                    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
                }
            }
        }
        for command in ["installdeps", "download", "look", "upload"] {
            let err = Cli::try_parse_from(["upt cpan", command, "--smoke", "Moo"]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn the_others_accept_what_install_does_with_few_exceptions() {
        let cli = command();
        let options = |name: &str| -> Vec<String> {
            cli.find_subcommand(name)
                .unwrap()
                .get_arguments()
                .map(|arg| format!("{arg:?}"))
                .collect()
        };
        let mut install = options("install");
        let count = install.len();
        install.retain(|arg| !arg.contains("\"reinstall\""));
        assert_eq!(install.len(), count - 1);
        // Nobody asked for the target of `installdeps` to be tested.
        let is_report = |arg: &String| {
            let all = ["report", "save_report", "no_report", "smoke", "no_smoke"];
            all.iter().any(|id| arg.contains(&format!("id: \"{id}\"")))
        };
        let without = |all: &[String]| -> Vec<String> {
            all.iter().filter(|arg| !is_report(arg)).cloned().collect()
        };
        assert_eq!(without(&install).len(), count - 6);
        assert_eq!(without(&install), options("installdeps"));
        // This leaves nothing behind that would not need all of it.
        for option in ["\"ephemeral_build_deps\"", "\"retest_on_promotion\""] {
            install.retain(|arg| !arg.contains(&format!("id: {option}")));
        }
        assert_eq!(install.len(), count - 3);
        // They are in another order in there.
        assert_eq!(without(&install), without(&options("test")));
        assert_eq!(options("test").len(), install.len());
    }

    #[test]
    fn download_and_look_only_accept_what_is_about_fetching() {
        let cli = command();
        let options = |name: &str| -> BTreeSet<String> {
            cli.find_subcommand(name)
                .unwrap()
                .get_arguments()
                .filter_map(|arg| arg.get_long().map(str::to_string))
                .collect()
        };
        let expected = [
            "dist",
            "metacpan-base-url",
            "mirror-base-url",
            "module",
            "source",
            "verbose",
        ]
        .map(str::to_string);
        for name in ["download", "look"] {
            assert_eq!(options(name), BTreeSet::from(expected.clone()));
            assert!(options(name).is_subset(&options("install")));
            for (args, kind) in [
                (&[][..], clap::error::ErrorKind::MissingRequiredArgument),
                (&["Moo", "Moose"], clap::error::ErrorKind::UnknownArgument),
                (&["Moo", "-n"], clap::error::ErrorKind::UnknownArgument),
                (
                    &["Moo", "--perl", "x"],
                    clap::error::ErrorKind::UnknownArgument,
                ),
                (
                    &["Moo", "--module", "--dist"],
                    clap::error::ErrorKind::ArgumentConflict,
                ),
            ] {
                let argv = [&["upt cpan", name], args].concat();
                let err = Cli::try_parse_from(argv).unwrap_err();
                assert_eq!(err.kind(), kind, "{name} {args:?}");
            }
        }
    }

    #[test]
    fn download_and_look_accept_the_verbose_flag() {
        for (args, expected) in [
            (&["Moo"][..], false),
            (&["-v", "Moo"], true),
            (&["Moo", "--verbose"], true),
        ] {
            for name in ["download", "look"] {
                let argv = [&["upt cpan", name], args].concat();
                let (Command::Download(args) | Command::Look(args)) = Cli::parse_from(argv).command
                else {
                    panic!("{name}");
                };
                assert_eq!(args.verbose, expected);
            }
        }
    }

    #[test]
    fn a_url_is_shown_without_secrets() {
        for (url, shown) in [
            ("https://m/a/B-1.0.tar.gz", "https://m/a/B-1.0.tar.gz"),
            ("ftp://me:secret@m/cpan", "ftp://***@m/cpan"),
            ("https://token@m/cpan", "https://***@m/cpan"),
            ("https://:secret@m/cpan", "https://***@m/cpan"),
            ("https://m/B.tgz#secret", "https://m/B.tgz#***"),
            ("https://token:x@m/B?a=b#c", "https://***@m/B?***#***"),
            ("https://m/B.tgz?Signature=secret", "https://m/B.tgz?***"),
            ("me:secret@m", "an invalid URL"),
        ] {
            assert_eq!(url_redact(url), shown);
        }
    }

    #[test]
    fn module_and_dist_exclude_each_other() {
        let args = install_args(&["install", "Moo"]);
        assert_eq!(kind(args.module, args.dist), None);
        let args = install_args(&["install", "--module", "Moo"]);
        assert_eq!(kind(args.module, args.dist), Some(Kind::Module));
        let args = install_args(&["install", "--dist", "Moo"]);
        assert_eq!(kind(args.module, args.dist), Some(Kind::Distribution));
        for both in [["--module", "--dist"], ["--dist", "--module"]] {
            let argv = ["upt cpan", "install", both[0], both[1], "Moo"];
            let err = Cli::try_parse_from(argv).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn install_accepts_source_and_url_overrides() {
        let args = install_args(&[
            "install",
            "JSON::PP",
            "--source",
            "mirror",
            "--metacpan-base-url",
            "https://api.example/",
            "--mirror-base-url",
            "https://cpan.example/",
        ]);
        assert_eq!(args.common.source, Some(SourceArg::Mirror));
        assert_eq!(
            args.common.metacpan_base_url.as_deref(),
            Some("https://api.example/")
        );
        assert_eq!(
            args.common.mirror_base_url.as_deref(),
            Some("https://cpan.example/")
        );
    }

    #[test]
    fn upload_does_not_accept_source_or_url_overrides() {
        assert!(
            Cli::try_parse_from(["upt cpan", "upload", "foo.tar.gz", "--source", "mirror"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "upt cpan",
                "upload",
                "foo.tar.gz",
                "--metacpan-base-url",
                "https://api.example/"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "upt cpan",
                "upload",
                "foo.tar.gz",
                "--mirror-base-url",
                "https://cpan.example/"
            ])
            .is_err()
        );
    }

    #[test]
    fn rejects_an_unknown_source_value() {
        assert!(
            Cli::try_parse_from(["upt cpan", "install", "JSON::PP", "--source", "cpanm"]).is_err()
        );
    }

    // -- install dep selection ------------------------------------------

    fn phase(requires: &[&str], recommends: &[&str], suggests: &[&str]) -> PhaseDependencies {
        let list = |names: &[&str]| names.iter().map(|m| dep(m, "0")).collect();
        PhaseDependencies {
            requires: list(requires),
            recommends: list(recommends),
            suggests: list(suggests),
            ..Default::default()
        }
    }

    fn sample_tree() -> Dependencies {
        Dependencies {
            configure: phase(&["ExtUtils::MakeMaker"], &["CfgRec"], &["CfgSug"]),
            build: phase(&[], &["BuildRec"], &[]),
            test: phase(&["Test::More"], &["TestRec"], &["TestSug"]),
            runtime: phase(&["Carp"], &["RunRec"], &["RunSug"]),
            ..Default::default()
        }
    }

    fn modules(deps: &[&Dependency]) -> Vec<String> {
        deps.iter().map(|d| d.module.clone()).collect()
    }

    #[test]
    fn phase_deps_defaults_to_requires_in_phase_order() {
        let tree = sample_tree();
        // configure, build, runtime, then test.
        assert_eq!(
            modules(&phase_deps(&tree, false, DepKinds::required(false, false))),
            ["ExtUtils::MakeMaker", "Carp", "Test::More"]
        );
        // `--no-test` drops the whole test phase.
        assert_eq!(
            modules(&phase_deps(&tree, true, DepKinds::required(false, false))),
            ["ExtUtils::MakeMaker", "Carp"]
        );
    }

    #[test]
    fn phase_deps_adds_recommends_and_suggests_when_asked() {
        let tree = sample_tree();

        // `--recommended`: every phase's `recommends`, after all the `requires`.
        assert_eq!(
            modules(&phase_deps(&tree, false, DepKinds::required(true, false))),
            [
                "ExtUtils::MakeMaker",
                "Carp",
                "Test::More",
                "CfgRec",
                "BuildRec",
                "RunRec",
                "TestRec",
            ]
        );

        // `--suggested` alone.
        assert_eq!(
            modules(&phase_deps(&tree, false, DepKinds::required(false, true))),
            [
                "ExtUtils::MakeMaker",
                "Carp",
                "Test::More",
                "CfgSug",
                "RunSug",
                "TestSug"
            ]
        );

        // Both, with `--no-test`: nothing from the test phase.
        assert_eq!(
            modules(&phase_deps(&tree, true, DepKinds::required(true, true))),
            [
                "ExtUtils::MakeMaker",
                "Carp",
                "CfgRec",
                "BuildRec",
                "RunRec",
                "CfgSug",
                "RunSug"
            ]
        );
    }

    #[test]
    fn phase_deps_for_try_flags_selects_only_the_optional_relationships() {
        let tree = sample_tree();
        let kinds = |recommends, suggests| DepKinds {
            requires: false,
            recommends,
            suggests,
        };

        // `--try-recommended`: recommends of every in-scope phase, no requires.
        assert_eq!(
            modules(&phase_deps(&tree, false, kinds(true, false))),
            ["CfgRec", "BuildRec", "RunRec", "TestRec"]
        );

        // `--try-recommended --try-suggested`, with `--no-test`.
        assert_eq!(
            modules(&phase_deps(&tree, true, kinds(true, true))),
            ["CfgRec", "BuildRec", "RunRec", "CfgSug", "RunSug"]
        );

        // Neither: nothing.
        assert!(phase_deps(&tree, false, kinds(false, false)).is_empty());
    }

    // -- run id / cache layout -------------------------------------------

    #[test]
    fn format_utc_renders_a_sortable_stamp() {
        assert_eq!(format_utc(0), "19700101T000000Z");
        assert_eq!(format_utc(1_704_067_200), "20240101T000000Z");
        // 2024 is a leap year: 2024-02-29 exists.
        assert_eq!(format_utc(1_709_164_800), "20240229T000000Z");
        assert_eq!(format_utc(1_709_251_199), "20240229T235959Z");
        // Stamps are lexically ordered by time.
        assert!(format_utc(1_000) < format_utc(2_000_000_000));
    }

    #[test]
    fn unique_run_dir_suffixes_on_collision() {
        let base = std::env::temp_dir().join(format!("upt-cpan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let a = unique_run_dir(&base, "20260101T000000Z").unwrap();
        let b = unique_run_dir(&base, "20260101T000000Z").unwrap();
        let c = unique_run_dir(&base, "20260101T000000Z").unwrap();

        assert_eq!(a.file_name().unwrap(), "20260101T000000Z");
        assert_eq!(b.file_name().unwrap(), "20260101T000000Z-01");
        assert_eq!(c.file_name().unwrap(), "20260101T000000Z-02");
        assert!(a.is_dir() && b.is_dir() && c.is_dir());
        // The bare stamp sorts before its suffixed siblings.
        assert!(a.file_name().unwrap() < b.file_name().unwrap());

        let _ = fs::remove_dir_all(&base);
    }

    // -- resolve helpers -----------------------------------------------

    #[test]
    fn free_name_avoids_other_builds_and_releases() {
        let dir = std::env::temp_dir().join(format!("upt-free-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let name = |label: &str| free_name(&dir, label);
        assert_eq!(name("Foo-1.00"), "Foo-1.00");

        // Another build of 1.00 is not taken for release 1.00_2, nor the other
        // way around.
        fs::create_dir(dir.join("Foo-1.00")).unwrap();
        assert_eq!(name("Foo-1.00"), "Foo-1.00.attempt-2");
        fs::create_dir(dir.join("Foo-1.00.attempt-2")).unwrap();
        assert_eq!(name("Foo-1.00_2"), "Foo-1.00_2");
        fs::create_dir(dir.join("Foo-1.00_2")).unwrap();
        assert_eq!(name("Foo-1.00"), "Foo-1.00.attempt-3");

        // Any file of a build counts, such as when it could not be unpacked.
        for end in [
            ".unpacking",
            ".install.log",
            ".configure.json",
            ".test.json",
        ] {
            let label = format!("Bar{}-1.00", end.replace('.', ""));
            fs::write(dir.join(format!("{label}{end}")), "").unwrap();
            assert_eq!(name(&label), format!("{label}.attempt-2"));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn archive_urls_are_escaped() {
        let path = "A/AR/ARISTOTLE/Text-Tabs+Wrap-2024.001.tar.gz";
        let resolved = resolved_from_index_path(path, "https://m/", "Text::Tabs").unwrap();
        let expected = "https://m/authors/id/A/AR/ARISTOTLE/Text-Tabs%2BWrap-2024.001.tar.gz";
        assert_eq!(resolved.url, expected);
        assert_eq!(resolved.distribution, "Text-Tabs+Wrap");
        assert_eq!(resolved.archive_name, "Text-Tabs+Wrap-2024.001.tar.gz");

        let url = archive_url("file:///m", "A/a%b#c?d+e");
        assert_eq!(url, "file:///m/authors/id/A/a%25b%23c%3Fd%2Be");
        let file = file_url_path(&url).unwrap().unwrap();
        assert_eq!(file, Path::new("/m/authors/id/A/a%b#c?d+e"));

        // This is not sent escaped.
        let ftp = parse_ftp_url(&archive_url("ftp://m/CPAN", "A/a+b")).unwrap();
        assert_eq!(ftp.path, "/CPAN/authors/id/A/a+b");
        let ftp = parse_ftp_url(&archive_url("ftp://m/CPAN", "A/a%b#c?d+e")).unwrap();
        assert_eq!(ftp.path, "/CPAN/authors/id/A/a%b#c?d+e");
    }

    #[tokio::test]
    async fn the_mirror_index_is_loaded_once_and_only_when_needed() {
        let dir = std::env::temp_dir().join(format!("upt-lazy-index-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("modules")).unwrap();
        let file = dir.join("modules/02packages.details.txt.gz");
        let client = Client::builder().build().unwrap();

        // There is no need for one, whatever the mirror is.
        assert!(resolver(None, None).index(&client).await.unwrap().is_none());

        let releases = Releases {
            source: CpanSource::Mirror,
            mirror_base_url: Url::from_directory_path(&dir).unwrap().to_string(),
            ..resolver(None, None)
        };
        let err = releases.resolve_module(&client, "Moo").await.unwrap_err();
        assert!(format!("{err:#}").contains("loading the mirror package index"));

        // Failing to is not remembered, unlike the index.
        let mut packages = PackageDetails::new();
        let path = "H/HA/HAARG/Moo-2.0.tar.gz".to_string();
        let entry = cpan_packagedetails::Entry::new("Moo", Some("2.0".to_string()), path);
        packages.add_entry(entry).unwrap();
        fs::write(&file, packages.to_gz_bytes().unwrap()).unwrap();
        releases.resolve_module(&client, "Moo").await.unwrap();
        fs::remove_dir_all(&dir).unwrap();
        releases.resolve_module(&client, "Moo").await.unwrap();
    }

    #[test]
    fn a_target_is_a_directory_if_it_is_written_as_one() {
        let cwd = std::env::current_dir().unwrap();
        let new = |spec: &str| Target::new(spec, Goal::Install);
        let directory = |dir: PathBuf| Target::Directory(dir);
        assert_eq!(new(".").unwrap(), directory(cwd.clone()));
        assert_eq!(new("./src").unwrap(), directory(cwd.join("src")));
        assert_eq!(new("src/cpan").unwrap(), directory(cwd.join("src/cpan")));
        let absolute = cwd.join("src").display().to_string();
        assert_eq!(new(&absolute).unwrap(), directory(cwd.join("src")));
        assert!(matches!(new("..").unwrap(), Target::Directory(_)));

        // `src` is there, but could be a name, and `B:` could be a drive.
        for name in ["src", "JSON::PP", "B::Keywords", "libwww-perl", "Foo-1.0"] {
            assert_eq!(new(name).unwrap(), Target::Name(name.to_string()));
        }
        for bad in ["./no-such-dir", "no/such", "/no/such/dir", "./Cargo.toml"] {
            let err = format!("{:#}", new(bad).unwrap_err());
            assert!(err.contains(bad) && err.contains("directory"), "{err}");
        }
    }

    #[test]
    fn a_target_is_an_archive_if_it_is_a_url_or_a_file() {
        let dir = std::env::temp_dir().join(format!("upt archive-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let new = |spec: &str| Target::new(spec, Goal::Install);
        for spec in [
            "https://example.org/Foo-1.0.tar.gz",
            "HTTP://me:pw@example.org/get?id=1#x",
            "ftp://example.org/a%20b.zip",
        ] {
            let url = Url::parse(spec).unwrap();
            assert_eq!(new(spec).unwrap(), Target::Archive(Archive::Url(url)));
        }
        // By what is in it, or what it is called.
        let zip = dir.join("no extension");
        fs::write(&zip, b"PK\x03\x04").unwrap();
        let tar = dir.join("x.tar.gz");
        fs::write(&tar, "").unwrap();
        for file in [zip, tar] {
            let expected = Target::Archive(Archive::File(file.clone()));
            assert_eq!(new(file.to_str().unwrap()).unwrap(), expected);
            let url = Url::from_file_path(&file).unwrap();
            assert_eq!(new(url.as_str()).unwrap(), expected, "{url}");
        }
        let text = dir.join("text");
        fs::write(&text, "text").unwrap();
        let url = |path: &Path| Url::from_file_path(path).unwrap().to_string();
        for (bad, why) in [
            (url(&text), "neither a directory nor an archive"),
            (url(&dir), "is not a file"),
            (url(&dir.join("none.tar.gz")), "none.tar.gz"),
            ("file://elsewhere/x.tar.gz".to_string(), "not a local path"),
            ("git://example.org/x".to_string(), "only http, https, ftp"),
            ("https://".to_string(), "not a valid URL"),
            ("https://me:hush@h:port/x".to_string(), "not a valid URL"),
            ("https:/me:hush@h/x".to_string(), "not a valid URL"),
            ("ftp:me:hush@h/x".to_string(), "not a valid URL"),
            (" https://me:hush@h/x".to_string(), "not a valid URL"),
            ("ht_tp://me:hush@h/x".to_string(), "not a valid URL"),
            (url(&text) + "?sig=hush", "neither a directory nor"),
            (url(&dir) + "#hush", "is not a file"),
            ("file:///no/x.zip?sig=hush".to_string(), "/no/x.zip"),
            ("file://me:hush@h/x.zip?hush".to_string(), "file"),
        ] {
            let err = format!("{:#}", new(&bad).unwrap_err());
            assert!(err.contains(why) && !err.contains("hush"), "{bad}: {err}");
        }
        for name in ["file::Foo", "ftp::x"] {
            assert_eq!(new(name).unwrap(), Target::Name(name.into()));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_url_is_saved_as_is_safe() {
        for (url, name) in [
            ("https://h/a/Foo-1.0.tar.gz?sig=x", "archive-Foo-1.0.tar.gz"),
            ("https://h/My%20Foo%2F..%2Fx.zip", "archive-My-Foo-..-x.zip"),
            ("https://h/%2e%2e%2f", "archive--"),
            ("https://h/unpacking", "archive-unpacking"),
            ("https://h/CON.zip", "archive-CON.zip"),
            ("https://h/a/", "archive-unknown"),
            ("https://h", "archive-unknown"),
        ] {
            assert_eq!(url_file_name(&Url::parse(url).unwrap()), name, "{url}");
        }
        let long = format!("https://h/{}.tar.gz", "x".repeat(500));
        let name = url_file_name(&Url::parse(&long).unwrap());
        assert!(name.len() == 108 && name.ends_with("x.tar.gz"), "{name}");
    }

    #[test]
    fn a_target_can_be_a_cpanfile_for_installdeps() {
        let dir = std::env::temp_dir().join(format!("upt-target-{}", std::process::id()));
        fs::create_dir_all(dir.join("dir/cpanfile")).unwrap();
        let file = dir.join("cpanfile");
        fs::write(&file, "").unwrap();
        let spec = file.to_str().unwrap();
        let target = Target::new(spec, Goal::InstallDeps).unwrap();
        assert_eq!(target, Target::Cpanfile(file.clone()));
        for goal in [Goal::Install, Goal::Test] {
            let err = Target::new(spec, goal).unwrap_err().to_string();
            assert!(err.contains("only for `installdeps`"), "{err}");
        }
        // Whatever it is called, a directory is one.
        let inner = dir.join("dir/cpanfile");
        let target = Target::new(inner.to_str().unwrap(), Goal::InstallDeps).unwrap();
        assert_eq!(target, Target::Directory(inner));
        let name = Target::new("cpanfile", Goal::InstallDeps).unwrap();
        assert_eq!(name, Target::Name("cpanfile".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_label_of_a_directory_is_what_it_is_called() {
        for (dir, label) in [
            ("/no/such/Foo-Bar-1.23", "Foo-Bar-1.23"),
            ("/no/such/Foo-Bar", "Foo-Bar"),
            ("/no/such/my project", "my-project"),
            ("/", "unknown"),
        ] {
            assert_eq!(directory_label(Path::new(dir)), label);
        }
    }

    #[test]
    fn local_names_are_safe_in_file_names() {
        assert_eq!(file_name_part("Foo-Bar_x+y"), "Foo-Bar_x+y");
        assert_eq!(file_name_part("1.00_01"), "1.00_01");
        assert_eq!(file_name_part("../../etc/x y"), "-..-etc-x-y");
        assert_eq!(file_name_part(".."), "unknown");
        assert_eq!(file_name_part(""), "unknown");
    }

    #[test]
    fn split_release_name_splits_on_the_version() {
        assert_eq!(
            split_release_name("JSON-PP-4.16"),
            Some(("JSON-PP".to_string(), "4.16".to_string()))
        );
        assert_eq!(
            split_release_name("Foo-Bar-1.23_04"),
            Some(("Foo-Bar".to_string(), "1.23_04".to_string()))
        );
        // A leading `v` is part of the version.
        assert_eq!(
            split_release_name("YAML-PP-v0.43.0"),
            Some(("YAML-PP".to_string(), "v0.43.0".to_string()))
        );
        assert_eq!(
            split_release_name("true-v1.0.2"),
            Some(("true".to_string(), "v1.0.2".to_string()))
        );
        assert_eq!(
            split_release_name("Foo-.9"),
            Some(("Foo".to_string(), ".9".to_string()))
        );
        // No trailing version segment: not a release-name split.
        assert_eq!(split_release_name("Foo-."), None);
        assert_eq!(split_release_name("Foo-v.9"), None);
        assert_eq!(split_release_name("Foo-validator"), None);
        assert_eq!(split_release_name("Foo-v"), None);
        // The digit must come right after the `v`.
        assert_eq!(split_release_name("Foo-vNext"), None);
        assert_eq!(split_release_name("Foo-vBeta1"), None);
        assert_eq!(split_release_name("Acme-Foo"), None);
        assert_eq!(split_release_name("nodash"), None);
    }

    #[test]
    fn name_and_version_prefers_explicit_fields_then_the_release_name() {
        assert_eq!(
            name_and_version(Some("JSON-PP"), Some("4.16"), None, "q").unwrap(),
            ("JSON-PP".to_string(), "4.16".to_string())
        );
        assert_eq!(
            name_and_version(None, None, Some("JSON-PP-4.16"), "q").unwrap(),
            ("JSON-PP".to_string(), "4.16".to_string())
        );
        assert!(name_and_version(None, None, None, "q").is_err());
    }

    #[test]
    fn archive_name_from_the_url_or_a_fallback() {
        assert_eq!(
            archive_name(
                "https://cpan.metacpan.org/authors/id/H/HA/HAARG/JSON-PP-4.16.tar.gz?x=1",
                "JSON-PP",
                "4.16"
            ),
            "JSON-PP-4.16.tar.gz"
        );
        assert_eq!(
            archive_name("https://example/no-file-here/", "Foo-Bar", "1.2"),
            "Foo-Bar-1.2.tar.gz"
        );
    }

    #[test]
    fn strip_archive_ext_handles_every_cpan_extension() {
        assert_eq!(strip_archive_ext("Foo-Bar-1.23.tar.gz"), "Foo-Bar-1.23");
        assert_eq!(strip_archive_ext("Foo-Bar-1.23.tgz"), "Foo-Bar-1.23");
        assert_eq!(strip_archive_ext("Foo-Bar-1.23.tar.bz2"), "Foo-Bar-1.23");
        assert_eq!(strip_archive_ext("Foo-Bar-1.23.tar.xz"), "Foo-Bar-1.23");
        assert_eq!(strip_archive_ext("Foo-Bar-1.23.zip"), "Foo-Bar-1.23");
        assert_eq!(strip_archive_ext("Foo-Bar-1.23"), "Foo-Bar-1.23");
    }

    fn index(entries: &[(&str, &str, &str)]) -> cpan_packagedetails::PackageDetails {
        let mut pd = cpan_packagedetails::PackageDetails::new();
        for (package, version, path) in entries {
            pd.add_entry(cpan_packagedetails::Entry::new(
                *package,
                Some(version.to_string()),
                *path,
            ))
            .unwrap();
        }
        pd
    }

    #[test]
    fn resolve_index_entry_by_module_name() {
        let pd = index(&[("JSON::PP", "4.16", "H/HA/HAARG/JSON-PP-4.16.tar.gz")]);
        let (r, _) =
            resolve_index_entry(&pd, "https://mirror.example/cpan/", "JSON::PP", None).unwrap();
        assert_eq!(r.distribution, "JSON-PP");
        assert_eq!(r.version, "4.16");
        assert_eq!(r.archive_name, "JSON-PP-4.16.tar.gz");
        assert_eq!(
            r.url,
            "https://mirror.example/cpan/authors/id/H/HA/HAARG/JSON-PP-4.16.tar.gz"
        );
        assert_eq!(r.checksum, None);
    }

    #[test]
    fn resolve_index_entry_falls_back_to_the_distribution_name() {
        let pd = index(&[
            ("LWP", "6.77", "O/OA/OALDERS/libwww-perl-6.77.tar.gz"),
            ("Try::Tiny", "0.31", "E/ET/ETHER/Try-Tiny-0.31.tar.gz"),
        ]);
        let (r, _) = resolve_index_entry(&pd, "https://m/", "Try-Tiny", None).unwrap();
        assert_eq!(r.distribution, "Try-Tiny");
        // Its main module does not have to correspond.
        let (r, _) = resolve_index_entry(&pd, "https://m/", "libwww-perl", None).unwrap();
        assert_eq!(r.distribution, "libwww-perl");
        assert_eq!(r.version, "6.77");
        assert_eq!(
            r.url,
            "https://m/authors/id/O/OA/OALDERS/libwww-perl-6.77.tar.gz"
        );
    }

    #[test]
    fn an_ambiguous_name_is_a_module_by_default() {
        let pd = index(&[
            ("Moo", "0.5", "A/AA/AAA/Cow-1.0.tar.gz"),
            ("Moo::Other", "0.5", "B/BB/BBB/Moo-2.0.tar.gz"),
            ("Sheep::Main", "0.5", "B/BB/BBB/Sheep-3.0.tar.gz"),
        ]);
        let resolve = |spec| {
            let (r, kind) = resolve_index_entry(&pd, "https://m/", spec, None).unwrap();
            (r.archive_name, kind)
        };
        assert_eq!(resolve("Moo"), ("Cow-1.0.tar.gz".to_string(), Kind::Module));
        let sheep = ("Sheep-3.0.tar.gz".to_string(), Kind::Distribution);
        assert_eq!(resolve("Sheep"), sheep);
        // Prerequisites are always modules.
        assert!(resolve_index_module(&pd, "https://m/", "Sheep").is_err());
    }

    /// An [`Installer`] that only resolves names.
    fn resolver(packages: Option<PackageDetails>, kind: Option<Kind>) -> Releases {
        Releases {
            kind,
            mirror_base_url: "https://m/".to_string(),
            metacpan_base_url: "https://c/".to_string(),
            verbose: false,
            source: match packages {
                Some(_) => CpanSource::Mirror,
                None => CpanSource::Metacpan,
            },
            packages: packages.map(OnceLock::from).unwrap_or_default(),
        }
    }

    /// Serves these JSON documents by path, and 404 for anything else.
    fn serve_json(documents: &'static [(&'static str, &'static str)]) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let (mut request, mut line) = (String::new(), String::new());
                let _ = stream.read_line(&mut request);
                while stream.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let path = request.split(' ').nth(1).unwrap_or_default();
                let (status, body) = documents
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map_or(("404 Not Found", "{}"), |(_, body)| ("200 OK", *body));
                let head = "Content-Type: application/json\r\nConnection: close";
                let length = body.len();
                let _ = write!(
                    stream.get_mut(),
                    "HTTP/1.1 {status}\r\n{head}\r\nContent-Length: {length}\r\n\r\n{body}"
                );
            }
        });
        port
    }

    /// In both sources, `Moo` is a module in the distribution Cow, and also a
    /// distribution without a module of that name; `Calf` is only a module, and
    /// `Sheep` only a distribution.
    #[tokio::test]
    async fn module_and_dist_allow_only_the_one_kind() {
        let port = serve_json(&[
            (
                "/download_url/Moo",
                r#"{"download_url":"https://c/Cow-1.0.tar.gz","release":"Cow-1.0",
                    "distribution":"Cow","version":"1.0"}"#,
            ),
            (
                "/download_url/Calf",
                r#"{"download_url":"https://c/Cow-1.0.tar.gz","release":"Cow-1.0",
                    "distribution":"Cow","version":"1.0"}"#,
            ),
            (
                "/release/Moo",
                r#"{"download_url":"https://c/Moo-2.0.tar.gz","name":"Moo-2.0",
                    "distribution":"Moo","version":"2.0"}"#,
            ),
            (
                "/release/Sheep",
                r#"{"download_url":"https://c/Sheep-3.0.tar.gz","name":"Sheep-3.0",
                    "distribution":"Sheep","version":"3.0"}"#,
            ),
            (
                "/module/Moo",
                r#"{"release":"Cow-1.0","version":"1.0",
                    "module":[{"name":"Moo::Inner","version":"9"},{"name":"Moo","version":"0.5"}]}"#,
            ),
            (
                "/module/Calf",
                r#"{"release":"Cow-0.9","module":[{"name":"Calf","version":"0.5"}]}"#,
            ),
        ]);
        let client = Client::builder()
            .base_url(format!("http://127.0.0.1:{port}/"))
            .build()
            .unwrap();
        let pd = || {
            let pd = index(&[
                ("Moo", "0.5", "A/AA/AAA/Cow-1.0.tar.gz"),
                ("Calf", "undef", "A/AA/AAA/Cow-1.0.tar.gz"),
                ("Moo::Other", "0.7", "B/BB/BBB/Moo-2.0.tar.gz"),
                ("Sheep::Main", "0.8", "B/BB/BBB/Sheep-3.0.tar.gz"),
            ]);
            // Read like a mirror's, where `undef` is no version.
            PackageDetails::load_bytes(&pd.to_gz_bytes().unwrap()).unwrap()
        };
        let (module, dist) = (Some(Kind::Module), Some(Kind::Distribution));
        let cow = Ok(("Cow-1.0.tar.gz", Kind::Module));
        let moo = Ok(("Moo-2.0.tar.gz", Kind::Distribution));
        let sheep = Ok(("Sheep-3.0.tar.gz", Kind::Distribution));
        for mirror in [false, true] {
            for (spec, kind, expected) in [
                ("Moo", None, cow),
                ("Moo", module, cow),
                ("Moo", dist, moo),
                ("Calf", None, cow),
                ("Calf", module, cow),
                ("Calf", dist, Err("distribution")),
                ("Sheep", None, sheep),
                ("Sheep", module, Err("module")),
                ("Sheep", dist, sheep),
                ("Goat", None, Err("Goat")),
                ("Goat", module, Err("module")),
                ("Goat", dist, Err("distribution")),
            ] {
                let context = format!("{spec} as {kind:?}, mirror: {mirror}");
                let releases = resolver(mirror.then(pd), kind);
                match (releases.resolve_spec(&client, spec).await, expected) {
                    (Ok((r, kind)), Ok(expected)) => {
                        assert_eq!((r.archive_name.as_str(), kind), expected, "{context}");
                    }
                    (Err(err), Err(expected)) => {
                        assert!(err.to_string().contains(expected), "{context}: {err}");
                    }
                    (got, _) => panic!("{context}: {got:?}"),
                }
            }

            // The version is the module's, in the release it resolved to.
            let releases = resolver(mirror.then(pd), None);
            let (release, _) = releases.resolve_spec(&client, "Moo").await.unwrap();
            let version = releases.module_version(&client, "Moo", &release).await;
            assert_eq!(version.as_deref(), Some("0.5"), "mirror: {mirror}");
            let version = releases.module_version(&client, "Calf", &release).await;
            assert_eq!(version, None, "mirror: {mirror}");

            // Prerequisites are modules whatever the option.
            let releases = resolver(mirror.then(pd), dist);
            let r = releases.resolve_module(&client, "Moo").await.unwrap();
            assert_eq!(r.distribution, "Cow", "mirror: {mirror}");
            assert!(releases.resolve_module(&client, "Sheep").await.is_err());
        }
    }

    #[test]
    fn resolve_index_entry_finds_the_newest_release_of_a_distribution() {
        let pd = index(&[
            ("Acme::Dropped", "0.1", "A/AA/AAA/Acme-Dist-1.9.tar.gz"),
            ("Acme::Dist", "0.1", "B/BB/BBB/Other-3.0.tar.gz"),
            ("Acme::Kept", "0.1", "A/AA/AAA/Acme-Dist-1.10.1.tar.gz"),
            ("Acme::Older", "0.1", "A/AA/AAA/Acme-Dist-1.8.tar.gz"),
        ]);
        // As versions, 1.9 is v1.900.
        let (r, _) = resolve_index_entry(&pd, "https://m/", "Acme-Dist", None).unwrap();
        assert_eq!(
            (r.distribution.as_str(), r.version.as_str()),
            ("Acme-Dist", "1.9")
        );
        // A module of a similar name does not make it another distribution.
        let pd = index(&[("Acme::Dist", "0.1", "B/BB/BBB/Other-3.0.tar.gz")]);
        assert!(resolve_index_entry(&pd, "https://m/", "Acme-Dist", None).is_err());
    }

    #[test]
    fn the_newest_release_does_not_depend_on_the_order_of_the_index() {
        // From the oldest to the newest.
        for versions in [
            &["1.8", "1.10.1", "1.9"][..],
            &["1.2", "1.10", "1.9"],
            &["v1.2.3", "v1.9.0", "v1.10.0"],
            // 1.2 is v1.200.0.
            &["v1.10.0", "1.2", "v1.201.0"],
            &["1.09", "1.10_01", "1.11"],
            &["1.10", "1.10_01"],
            &["0.99_99", "1.00"],
            // The same to Perl.
            &["1.1_0", "1.10"],
            &["1.0_0", "1.00"],
            // These are not versions.
            &["9.0a", "0.01"],
            &["1.0a", "9.0b", "0.01_01"],
            &["9_9", "2.00"],
            &["1.2_3_4", "9_9", "v9.2_3.4", "0.01"],
            &["9_9", "1.2_3", "1.24"],
            // This is 0.9.
            &["0.8", ".9", "0.91"],
            &[".1_2", "0.13", ".2"],
        ] {
            // The modules have versions that say the opposite.
            let entries: Vec<(String, String, String)> = (versions.iter().enumerate())
                .map(|(n, version)| {
                    let path = format!("A/AA/AAA/Acme-Dist-{version}.tar.gz");
                    (format!("Acme::M{n}"), format!("{}", 100 - n), path)
                })
                .collect();
            let entries: Vec<(&str, &str, &str)> = (entries.iter())
                .map(|(module, version, path)| (&**module, &**version, &**path))
                .collect();
            for start in 0..entries.len() {
                let mut order = entries.clone();
                order.rotate_left(start);
                for order in [order.clone(), order.into_iter().rev().collect()] {
                    let pd = index(&order);
                    let (r, _) = resolve_index_entry(&pd, "https://m/", "Acme-Dist", None).unwrap();
                    assert_eq!(&r.version, versions.last().unwrap(), "{order:?}");
                    // A module is still what the index says.
                    let (module, _, path) = entries[0];
                    let (r, _) = resolve_index_entry(&pd, "https://m/", module, None).unwrap();
                    assert!(path.ends_with(&r.archive_name), "{order:?}");
                }
            }
        }
    }

    #[test]
    fn releases_that_are_equally_new_are_always_chosen_the_same_way() {
        for paths in [
            // The last of each.
            [
                "A/AA/AAA/Acme-Dist-1.0.tar.gz",
                "B/BB/BBB/Acme-Dist-1.0.tar.gz",
            ],
            [
                "A/AA/AAA/Acme-Dist-1.0.tar.gz",
                "A/AA/AAA/Acme-Dist-1.0.zip",
            ],
            [
                "A/AA/AAA/Acme-Dist-1.0.tar.gz",
                "A/AA/AAA/Acme-Dist-1.00.tar.gz",
            ],
            [
                "A/AA/AAA/Acme-Dist-1.0a.tar.gz",
                "A/AA/AAA/Acme-Dist-1.0b.tar.gz",
            ],
            // The version counts before the path.
            [
                "B/BB/BBB/Acme-Dist-1.0.tar.gz",
                "A/AA/AAA/Acme-Dist-1.1.tar.gz",
            ],
        ] {
            let last = paths[1];
            for (first, second) in [(0, 1), (1, 0)] {
                let pd = index(&[
                    ("Acme::One", "1", paths[first]),
                    ("Acme::Two", "1", paths[second]),
                    ("Acme::Three", "1", paths[first]),
                ]);
                let (r, _) = resolve_index_entry(&pd, "https://m/", "Acme-Dist", None).unwrap();
                assert_eq!(r.url, format!("https://m/authors/id/{last}"));
            }
        }
    }

    #[test]
    fn resolve_index_entry_accepts_a_version_with_a_leading_v() {
        let pd = index(&[
            ("YAML::PP", "v0.43.0", "T/TI/TINITA/YAML-PP-v0.43.0.tar.gz"),
            ("Foo::Main", "v1.2.3", "A/AA/AAA/Foo-Dist-v1.2.3.tar.gz"),
        ]);
        let (r, _) = resolve_index_entry(&pd, "https://m/", "YAML::PP", None).unwrap();
        assert_eq!(r.distribution, "YAML-PP");
        assert_eq!(r.version, "v0.43.0");
        assert_eq!(r.archive_name, "YAML-PP-v0.43.0.tar.gz");
        // Found by scan.
        let (r, _) = resolve_index_entry(&pd, "https://m/", "Foo-Dist", None).unwrap();
        assert_eq!(r.distribution, "Foo-Dist");
        assert_eq!(r.version, "v1.2.3");
    }

    #[test]
    fn resolve_index_entry_errors_when_absent() {
        let pd = index(&[("Foo::Bar", "1.0", "A/AA/AAA/Foo-Bar-1.0.tar.gz")]);
        let err = resolve_index_entry(&pd, "https://m/", "No::Such::Module", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not in the mirror package index"), "{err}");
    }

    #[test]
    fn file_url_path_maps_only_file_urls_to_local_paths() {
        assert_eq!(file_url_path("https://cpan.example/x").unwrap(), None);
        assert_eq!(file_url_path("http://127.0.0.1:9/x").unwrap(), None);

        assert_eq!(
            file_url_path("file:///srv/CPAN/modules/02packages.details.txt.gz").unwrap(),
            Some(PathBuf::from("/srv/CPAN/modules/02packages.details.txt.gz"))
        );
        // Percent-encoded bytes are decoded.
        assert_eq!(
            file_url_path("file:///tmp/my%20mirror/x").unwrap(),
            Some(PathBuf::from("/tmp/my mirror/x"))
        );

        // A remote host in a file:// URL is not a local path (on unix).
        #[cfg(unix)]
        assert!(file_url_path("file://elsewhere/srv/CPAN/x").is_err());
    }

    #[test]
    fn parse_ftp_url_defaults_to_anonymous_and_port_21() {
        let t = parse_ftp_url("ftp://ftp.example.org/pub/CPAN/modules/02packages.details.txt.gz")
            .unwrap();
        assert_eq!(t.host, "ftp.example.org");
        assert_eq!(t.port, 21);
        assert_eq!(t.user, "anonymous");
        assert_eq!(t.pass, "anonymous@");
        assert_eq!(t.path, "/pub/CPAN/modules/02packages.details.txt.gz");

        let t = parse_ftp_url("ftp://bob:s3cr3t@mirror.example:2121/CPAN/x").unwrap();
        assert_eq!(
            (t.user.as_str(), t.pass.as_str(), t.port),
            ("bob", "s3cr3t", 2121)
        );

        assert_eq!(parse_ftp_url("ftp://h/a%20b%25").unwrap().path, "/a b%");
        let t = parse_ftp_url("ftp://me%40home:p%40ss%3A%25@h/x").unwrap();
        assert_eq!((t.user.as_str(), t.pass.as_str()), ("me@home", "p@ss:%"));
        // These would send a command of their own.
        for bad in [
            "ftp://me:hush@h/a%0D%0ADELE%20b",
            "ftp://me:hush@h/%ff",
            "ftp://hush%0D%0ADELE%20b:x@h/a",
            "ftp://hush%0Ab@h/a",
            "ftp://me:hush%0Db@h/a",
            "ftp://me:hush%00@h/a",
            "ftp://me:hush%ff@h/a",
        ] {
            let err = format!("{:#}", parse_ftp_url(bad).unwrap_err());
            assert!(!err.contains("hush"), "{err}");
        }

        // `ftps` is rejected; only plain FTP is supported.
        assert!(parse_ftp_url("ftps://secure.example/x").is_err());
        assert!(parse_ftp_url("http://not.ftp/x").is_err());
    }

    #[test]
    fn parse_pasv_port_reads_the_high_low_byte_pair() {
        assert_eq!(
            parse_pasv_port("227 Entering Passive Mode (127,0,0,1,197,102)"),
            Some(197 * 256 + 102)
        );
        assert_eq!(
            parse_pasv_port("227 Entering Passive Mode (192,168,0,1,0,21)."),
            Some(21)
        );
        assert_eq!(parse_pasv_port("227 no tuple here"), None);
        assert_eq!(parse_pasv_port("227 (1,2,3)"), None);
    }

    // -- step bookkeeping --------------------------------------------------

    #[test]
    fn envelope_key_order_matches_upt_dist() {
        let v = envelope(Some(json!({ "configure": [] })), "out", 2, false);
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["prereqs", "output", "exit", "success"]);
        assert_eq!(v["output"], json!("out"));
        assert_eq!(v["exit"], json!(2));
        assert_eq!(v["success"], json!(false));

        // No prereqs for build/test/install.
        let v = envelope(None, "", 0, true);
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["output", "exit", "success"]);
    }

    #[test]
    fn exit_code_maps_success_failure_and_signal() {
        assert_eq!(exit_code_parts(true, Some(0)), 0);
        assert_eq!(exit_code_parts(false, Some(2)), 2);
        assert_eq!(exit_code_parts(false, Some(256)), 1); // truncates to 0 -> 1
        assert_eq!(exit_code_parts(false, None), 1); // signal
    }

    #[test]
    fn verify_sha256_matches_is_case_insensitive_and_catches_mismatch() {
        // echo -n hello | sha256sum
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify_sha256(b"hello", Some(&digest.to_uppercase()), "x").is_ok());
        assert!(verify_sha256(b"hello", Some(digest), "x").is_ok());
        assert!(verify_sha256(b"hello!", Some(digest), "x").is_err());
        // Missing digest: a warning, not an error.
        assert!(verify_sha256(b"hello", None, "x").is_ok());
    }

    #[test]
    fn format_missing_shows_real_constraints_only() {
        assert_eq!(
            format_missing(&[dep("Foo::Bar", ">= 1.0"), dep("Baz", "0"), dep("Q", "")]),
            "Foo::Bar (>= 1.0), Baz, Q"
        );
    }

    #[test]
    fn civil_from_days_round_trips_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }
}
