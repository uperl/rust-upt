//! `upt perl build`: build a perl from source, install it where it is expected, and register
//! it as a `[perl.<name>]`.
//!
//! The work is that of [`upt perlbuild`](crate::perlbuild), and so of the `perl-build` crate:
//! this shares how that is set up. But it does it in steps, since what the perl is called and
//! where it goes can depend on what is in the source:
//!
//! 1. what is known without that is checked, before anything is downloaded;
//! 2. the source is downloaded and unpacked, and its version is looked up in there;
//! 3. the name and the prefix are final now, and are checked again, and the prefix is
//!    [reserved](Reserved) by making the directory;
//! 4. it is patched, configured, built, tested if asked for, and installed;
//! 5. it is run, and only registered if it is the version that it should be.
//!
//! Nothing that exists is ever replaced, neither a prefix nor a `[perl.<name>]`. So nothing
//! that is passed to `./Configure` may have it install anything elsewhere: see
//! [`check_option`]. The same goes for the environment: see [`clear_environment`].

use std::fs;
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Arg, ArgAction, ArgMatches, Args, FromArgMatches, ValueHint};
use perl_build::{Built, PerlReleases, symlink_devel_executables};
use regex::Regex;

use crate::cpan::{fetch, metacpan_api, url_redact};
use crate::perlbuild::{self, BLEAD_URL, NO_MAN, USE_DEVEL};

/// Arguments for `upt perl build`.
#[derive(Debug, Args)]
pub(super) struct BuildArgs {
    /// What to build: a version on CPAN such as `5.42.0`, `blead`, an `http` or `https` URL,
    /// or the path of a source tarball.
    #[arg(value_name = "SOURCE", value_hint = ValueHint::AnyPath)]
    source: String,

    #[command(flatten)]
    configure: ConfigureOptions,

    /// Name for the new `[perl.<name>]` section, which must not already be in use. The
    /// default is the version, or `blead`.
    #[arg(long, value_name = "NAME")]
    perl: Option<String>,

    /// Where to install it. This must not exist yet, not even as an empty directory. The
    /// default is `~/opt/perl/<version>`, or `~/opt/perl/blead`.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    prefix: Option<PathBuf>,

    /// Do not install manual pages.
    #[arg(long, alias = "noman")]
    no_man: bool,

    /// Build, and test, with this many jobs at a time. The default is the number of CPUs.
    #[arg(long, short = 'j', value_name = "N")]
    jobs: Option<NonZeroUsize>,

    /// Run the test suite after building, and do not install if it fails.
    #[arg(long, conflicts_with = "no_test")]
    test: bool,

    /// Do not run the test suite. This is the default.
    #[arg(long)]
    no_test: bool,

    /// Link executables that have the version in their name to one without it, such as
    /// `perl` to `perl5.43.5`. This is the default for development releases, `blead`, and
    /// with `-Dusedevel`.
    #[arg(long, conflicts_with = "no_symlink_devel_executables")]
    symlink_devel_executables: bool,

    /// Do not do that. The perl is then registered by the name that has the version.
    #[arg(long)]
    no_symlink_devel_executables: bool,

    /// Unpack and build in here, and leave it there. The default is a temporary directory,
    /// which is removed if all goes well.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    build_dir: Option<PathBuf>,

    /// Download the source tarball to here, and leave it there.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    tarball_dir: Option<PathBuf>,

    /// Set `PERL5_PATCHPERL_PLUGIN` for an external `patchperl`.
    #[arg(long, value_name = "PLUGIN")]
    patches: Option<String>,
}

/// The `-D`, `-U` and `-A` for `./Configure`, in the order they were given, which matters if
/// one is about the same as another. A derived struct would have a list of each.
#[derive(Debug, Default)]
struct ConfigureOptions(Vec<String>);

/// Their letters, and the names of their values, and what they are for.
const CONFIGURE_OPTIONS: [(char, &str, &str); 3] = [
    (
        'D',
        "DEFINE",
        "Pass -D<DEFINE> to ./Configure, such as -Dusethreads. Can be repeated",
    ),
    (
        'U',
        "UNDEF",
        "Pass -U<UNDEF> to ./Configure. Can be repeated",
    ),
    (
        'A',
        "APPEND",
        "Pass -A<APPEND> to ./Configure, such as -Accflags=-O3. Can be repeated",
    ),
];

impl Args for ConfigureOptions {
    fn augment_args(command: clap::Command) -> clap::Command {
        let args = CONFIGURE_OPTIONS.map(|(short, name, help)| {
            Arg::new(name)
                .short(short)
                .value_name(name)
                .help(help)
                .action(ArgAction::Append)
                .allow_hyphen_values(true)
                .value_parser(clap::builder::NonEmptyStringValueParser::new())
        });
        command.args(args)
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for ConfigureOptions {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let mut found = Vec::new();
        for (short, name, _) in CONFIGURE_OPTIONS {
            let indices = matches.indices_of(name).into_iter().flatten();
            let values = matches.get_many::<String>(name).into_iter().flatten();
            found.extend(indices.zip(values.map(|value| format!("-{short}{value}"))));
        }
        found.sort();
        Ok(Self(found.into_iter().map(|(_, option)| option).collect()))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// Where the source comes from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    Blead,
    Url(String),
    /// A local file, as an absolute path.
    Tarball(PathBuf),
    /// On CPAN.
    Version(String),
}

impl Source {
    /// Tell by how it is written.
    fn new(source: &str) -> Result<Self> {
        // This becomes part of a path.
        static VERSION: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[0-9]+\.[0-9][0-9A-Za-z._-]*$").unwrap());
        if source == "blead" {
            return Ok(Source::Blead);
        }
        if perlbuild::is_url(source) {
            return Ok(Source::Url(source.to_string()));
        }
        let extensions = [".tar", ".gz", ".tgz", ".bz2", ".tbz", ".xz", ".txz", ".zip"];
        if source.contains(std::path::is_separator)
            || extensions.iter().any(|end| source.ends_with(end))
        {
            let what = || format!("source tarball {source}");
            if !fs::metadata(source).with_context(what)?.is_file() {
                bail!("{source} is not a file");
            }
            return Ok(Source::Tarball(
                std::path::absolute(source).with_context(what)?,
            ));
        }
        let version = source.strip_prefix("perl-").unwrap_or(source);
        if !VERSION.is_match(version) {
            bail!("{source} is not a version such as 5.42.0, `blead`, a URL, or a source tarball");
        }
        Ok(Source::Version(version.to_string()))
    }

    /// What it is going to be called, as far as that can be told without looking into it.
    fn expected(&self) -> Option<String> {
        let name = match self {
            Source::Blead => return Some("blead".to_string()),
            Source::Version(version) => {
                return parse_version(version).map(|_| version.clone());
            }
            Source::Url(url) => file_name(url),
            Source::Tarball(path) => path.file_name()?.to_string_lossy().into_owned(),
        };
        let name = name.strip_prefix("perl-")?;
        let end = [".tar", ".tgz", ".tbz", ".txz", ".zip"]
            .iter()
            .find_map(|end| name.find(end))?;
        parse_version(&name[..end]).map(|_| name[..end].to_string())
    }
}

/// The last part of the path of `url`.
fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or_default().to_string()
}

/// The numbers of a perl version like `5.42.0` or `5.42.0-RC1`. Older ones like `5.005_03` do
/// not have three.
fn parse_version(version: &str) -> Option<[u32; 3]> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]+)\.([0-9]+)\.([0-9]+)(?:-(?:RC|TRIAL)[0-9]*)?$").unwrap()
    });
    let found = VERSION.captures(version)?;
    let number = |n: usize| found[n].parse().ok();
    Some([number(1)?, number(2)?, number(3)?])
}

/// The version that `patchlevel.h` in the source tree at `src` has.
fn version_in(src: &Path) -> Option<[u32; 3]> {
    static DEFINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*#\s*define\s+PERL_(REVISION|VERSION|SUBVERSION)\s+([0-9]+)").unwrap()
    });
    let text = fs::read(src.join("patchlevel.h")).ok()?;
    let text = String::from_utf8_lossy(&text);
    let number = |name: &str| {
        let mut all = DEFINE.captures_iter(&text);
        all.find(|found| &found[1] == name)?[2].parse().ok()
    };
    Some([
        number("REVISION")?,
        number("VERSION")?,
        number("SUBVERSION")?,
    ])
}

/// Whether that is a development release: 5.7, 5.9 and so on. `Configure` refuses to go on
/// with one, unless there is `-Dusedevel`.
fn is_devel([revision, version, _]: [u32; 3]) -> bool {
    revision == 5 && version >= 7 && version % 2 == 1
}

/// What an unpacked source turned out to be.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    /// What to call it, if that is safe to say. A snapshot can have the version of a release
    /// that it is not.
    label: Option<String>,
    /// Its version, unless it is very old.
    version: Option<[u32; 3]>,
    is_devel: bool,
}

/// Find that out for the `source` at `src`. For one from CPAN, `release` is its version there.
fn identify(source: &Source, src: &Path, release: Option<&str>) -> Result<Identity> {
    let version = version_in(src);
    let label = match source {
        Source::Blead => Some("blead".to_string()),
        Source::Version(_) => {
            let release = release.expect("it was looked up");
            if let (Some(found), Some(expected)) = (version, parse_version(release))
                && found != expected
            {
                bail!(
                    "the source of perl {release} says that it is {}",
                    dotted(found)
                );
            }
            Some(release.to_string())
        }
        Source::Url(_) | Source::Tarball(_) => {
            // It only has all of the version of a release candidate in its name.
            let name = src.file_name().unwrap_or_default().to_string_lossy();
            let label = name.strip_prefix("perl-").unwrap_or_default();
            let is_it = version.is_some() && parse_version(label) == version;
            is_it.then(|| label.to_string())
        }
    };
    let by_label = label.as_deref().and_then(parse_version);
    let is_devel = *source == Source::Blead || version.or(by_label).is_some_and(is_devel);
    Ok(Identity {
        label,
        version,
        is_devel,
    })
}

fn dotted([revision, version, subversion]: [u32; 3]) -> String {
    format!("{revision}.{version}.{subversion}")
}

/// What it will be called, and where it will be.
#[derive(Debug, PartialEq, Eq)]
struct Destination {
    name: String,
    prefix: PathBuf,
}

/// Fail if `./Configure` could install something outside of the `prefix`, if that is known,
/// because of `option`, which is a `-D`, `-U` or `-A`. What it takes for these is mostly the
/// name of a variable, and there are many that say where to install something.
fn check_option(option: &str, prefix: Option<&Path>) -> Result<()> {
    /// Those that are set to a directory. There is an `...exp` for each, which `Configure`
    /// works out from that.
    static DIRECTORY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)^(?: bin | scriptdir | privlib | archlib
                | (?:site|vendor)(?:prefix | lib(?:_stem)? | arch | bin | script)
                | (?:site|vendor)?(?:man|html)[0-9]dir )$",
        )
        .unwrap()
    });
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap());
    let (letter, rest) = option.split_at(2);
    let (name, value) = match rest.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (rest, None),
    };
    // Such as `-Aprepend:ccflags=...`. Without that, it appends.
    let (action, name) = match name.split_once(':') {
        Some((action, name)) if letter == "-A" => (action, name),
        _ => ("", name),
    };
    // It makes shell code of all this.
    if !NAME.is_match(name) || option.contains(['\n', '\r', '\0']) {
        bail!("{option:?} is not an option that ./Configure takes");
    }
    if action == "eval" {
        bail!(
            "{option} is not supported, since it can change anything, such as where it is \
             installed; `upt perlbuild` takes it"
        );
    }
    if name.starts_with("prefix") {
        bail!("use --prefix instead of {letter}{name}, to have the perl registered where it is");
    }
    // This one is about `/usr/bin/perl`, and can be turned off.
    if name == "installusrbinperl" && letter == "-U" {
        return Ok(());
    }
    let base = name.strip_suffix("exp").unwrap_or(name);
    let is_directory = DIRECTORY.is_match(base);
    // `installbin` and so on are where it goes if that is not where it is used.
    let is_other = name.starts_with("install") || name.starts_with("initialinstall");
    if !is_directory && !is_other {
        return Ok(());
    }
    if name != base || is_other || letter != "-D" {
        bail!("{option} is not supported, since it changes where the perl is installed");
    }
    let Some(prefix) = prefix else {
        return Ok(());
    };
    let value = value.unwrap_or_default();
    let is_none = matches!(value.trim(), "" | "none");
    let path = Path::new(value);
    let has_parent = path.components().any(|c| c == Component::ParentDir);
    if !is_none && (has_parent || !path.starts_with(prefix)) {
        bail!(
            "{option} would install something outside of {}",
            prefix.display()
        );
    }
    Ok(())
}

/// Fail if there is a file or directory where a perl is to be installed, whatever it is, or if
/// it could not be installed there.
fn check_prefix(prefix: &Path) -> Result<()> {
    // This finds a broken link, too.
    match fs::symlink_metadata(prefix) {
        Ok(_) => return Err(exists(prefix)),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound) => {}
        Err(err) => return Err(err).with_context(|| format!("looking at {}", prefix.display())),
    }
    // Not even `Configure` puts it in quotes everywhere.
    let is_bad = |c: char| c.is_whitespace() || "'\"`$\\;&|<>()*?[]{}#!".contains(c);
    if cfg!(not(windows))
        && let Some(bad) = prefix.to_string_lossy().chars().find(|c| is_bad(*c))
    {
        bail!(
            "perl cannot be built for {}, which has {bad:?} in it; use another --prefix",
            prefix.display()
        );
    }
    Ok(())
}

/// The error for a `prefix` that is there already.
fn exists(prefix: &Path) -> anyhow::Error {
    let is_empty = fs::read_dir(prefix).is_ok_and(|mut entries| entries.next().is_none());
    let why = match is_empty {
        true => " (it is empty; another build can be using it, or was interrupted)",
        false => "",
    };
    anyhow!(
        "{} already exists{why}; use --prefix to install it elsewhere",
        prefix.display()
    )
}

/// The directory that a perl is to be installed to, which was not there before. So no other
/// build installs to it as well.
struct Reserved<'a>(&'a Path);

impl<'a> Reserved<'a> {
    fn new(prefix: &'a Path) -> Result<Self> {
        if let Some(parent) = prefix.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        match fs::create_dir(prefix) {
            Ok(()) => Ok(Self(prefix)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Err(exists(prefix)),
            Err(err) => Err(err).with_context(|| format!("creating {}", prefix.display())),
        }
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        // This fails if anything was installed.
        let _ = fs::remove_dir(self.0);
    }
}

impl BuildArgs {
    /// The name and the prefix, each if it is known, for a source that is called `label`.
    fn destination(&self, label: Option<&str>) -> Result<(Option<String>, Option<PathBuf>)> {
        let name = self.perl.clone().or_else(|| label.map(str::to_string));
        let prefix = match (&self.prefix, label) {
            (Some(prefix), _) => Some(
                std::path::absolute(prefix)
                    .with_context(|| format!("invalid prefix {}", prefix.display()))?,
            ),
            (None, Some(label)) => {
                let home = dirs::home_dir()
                    .context("could not determine the home directory; use --prefix")?;
                Some(home.join("opt").join("perl").join(label))
            }
            (None, None) => None,
        };
        Ok((name, prefix))
    }

    /// Check what is known of the name and the prefix by now.
    fn check(&self, cx: &crate::Cx, label: Option<&str>) -> Result<Option<Destination>> {
        let (name, prefix) = self.destination(label)?;
        if let Some(name) = &name {
            super::check_new_name(cx, name)?;
        }
        for option in &self.configure.0 {
            check_option(option, prefix.as_deref())?;
        }
        if let Some(prefix) = &prefix {
            check_prefix(prefix)?;
        }
        Ok(name
            .zip(prefix)
            .map(|(name, prefix)| Destination { name, prefix }))
    }

    /// All options for `./Configure`.
    fn configure_options(&self, is_devel: bool) -> Vec<String> {
        let mut options = vec!["-de".to_string()];
        if is_devel && !self.has_option("usedevel") {
            options.push(USE_DEVEL.to_string());
        }
        options.extend(self.configure.0.iter().cloned());
        if self.no_man {
            options.extend(NO_MAN.map(str::to_string));
        }
        options
    }

    /// Whether there is a `-D` or `-U` for the variable `name`.
    fn has_option(&self, name: &str) -> bool {
        self.configure.0.iter().any(|option| {
            let rest = option.strip_prefix("-D").or(option.strip_prefix("-U"));
            rest.is_some_and(|rest| rest.split('=').next() == Some(name))
        })
    }

    fn wants_symlinks(&self, is_devel: bool) -> bool {
        let is_default = is_devel || self.configure.0.iter().any(|o| o.starts_with(USE_DEVEL));
        !self.no_symlink_devel_executables && (self.symlink_devel_executables || is_default)
    }
}

/// Where the source is downloaded and unpacked, as far as there is no directory for that.
struct Work(PathBuf);

impl Work {
    fn new() -> Result<Self> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.unwrap_or_default().as_nanos();
        let name = format!("upt-perl-build-{}-{now}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // It fails if there is one.
        builder
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self(dir))
    }

    /// `dir`, or one in here that is called `name`, which is there then.
    fn dir(&self, dir: Option<&PathBuf>, name: &str) -> Result<PathBuf> {
        let dir = dir.cloned().unwrap_or_else(|| self.0.join(name));
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        std::path::absolute(&dir).with_context(|| format!("invalid directory {}", dir.display()))
    }
}

/// What is not passed on to a build: options for `make`, and what the `Makefile` and the
/// scripts that install perl take from the environment. All of them can have it install
/// something elsewhere, or by another name.
const REDIRECTS: [&str; 13] = [
    // The `perl-build` crate passes these on to `make`.
    "PERL_BUILD_COMPILE_OPTIONS",
    "PERL_BUILD_INSTALL_OPTIONS",
    // It takes a variable that is not set in the `Makefile` from the environment.
    "DESTDIR",
    "INSTALLFLAGS",
    "STRIPFLAGS",
    // `installperl` and `ExtUtils::Install`.
    "PERLNAME",
    "PERLNAME_VERBASE",
    "PERL_INSTALL_ROOT",
    // For another perl, such as by `local::lib`.
    "PERL_MM_OPT",
    "PERL_MB_OPT",
    // Another `make` can have set these for this one.
    "MAKEFLAGS",
    "GNUMAKEFLAGS",
    "MAKEFILES",
];

/// Those that are routinely set for something else, so there is no need to tell.
const ROUTINE: [&str; 4] = ["PERL_MM_OPT", "PERL_MB_OPT", "MAKEFLAGS", "MAKEFILES"];

/// Remove the [`REDIRECTS`] from the environment, and tell which. Only call this before there
/// is an async runtime or any other thread.
fn clear_environment() {
    let mut ignored = Vec::new();
    for name in REDIRECTS {
        let Some(value) = std::env::var_os(name) else {
            continue;
        };
        // `win32\Makefile` cannot do without that if it is not found out. That is only a word.
        let kept = kept_options(name, &value.to_string_lossy());
        // SAFETY: there is only one thread, as said above, so nothing reads it meanwhile.
        match &kept {
            Some(kept) => unsafe { std::env::set_var(name, kept) },
            None => unsafe { std::env::remove_var(name) },
        }
        let is_changed = kept.as_deref().map(std::ffi::OsStr::new) != Some(&value);
        if is_changed && !value.is_empty() && !ROUTINE.contains(&name) {
            ignored.push(name);
        }
    }
    if !ignored.is_empty() {
        eprintln!(
            "warning: {} in the environment is ignored, since it can change where the perl is \
             installed; `upt perlbuild` uses it",
            ignored.join(", ")
        );
    }
}

/// What is left of the `value` of the variable `name`, which is about the compiler on Windows.
fn kept_options(name: &str, value: &str) -> Option<String> {
    if !cfg!(windows) || name != "PERL_BUILD_COMPILE_OPTIONS" {
        return None;
    }
    let mut words = value.split_whitespace();
    let is_it = |word: &&str| {
        let compiler = word.strip_prefix("CCTYPE=");
        compiler.is_some_and(|c| c.chars().all(|c| c.is_ascii_alphanumeric()))
    };
    words.find(is_it).map(str::to_string)
}

/// `upt perl build`.
pub(super) fn run(cx: &crate::Cx, args: BuildArgs) -> Result<i32> {
    perlbuild::init_logging();
    let source = Source::new(&args.source)?;
    // Before anything that takes long, as far as this is known.
    args.check(cx, source.expected().as_deref())?;
    clear_environment();
    if let Some(plugin) = &args.patches {
        perlbuild::set_patch_plugin(plugin);
    }

    let work = Work::new()?;
    let result = build(cx, &args, &source, &work);
    match &result {
        Ok(()) => {
            if let Err(err) = fs::remove_dir_all(&work.0) {
                eprintln!("warning: could not remove {}: {err}", work.0.display());
            }
        }
        // To look at what went wrong, unless there is nothing.
        Err(_) => {
            for dir in ["tarball", "src"] {
                let _ = fs::remove_dir(work.0.join(dir));
            }
            if fs::remove_dir(&work.0).is_err() {
                eprintln!(
                    "note: what there is of the build is in {}",
                    work.0.display()
                );
            }
        }
    }
    result.map(|()| 0)
}

fn build(cx: &crate::Cx, args: &BuildArgs, source: &Source, work: &Work) -> Result<()> {
    let (tarball, release) = tarball(cx, args, source, work)?;
    if let Some(release) = &release {
        // This can be the first time that this is known.
        args.check(cx, Some(release))?;
    }
    let build_dir = work.dir(args.build_dir.as_ref(), "src")?;
    let src = perl_build::extract_tarball(&tarball, &build_dir)?;
    let identity = identify(source, &src, release.as_deref())?;
    let Some(to) = args.check(cx, identity.label.as_deref())? else {
        bail!(
            "there is no telling which release of perl this is, so it takes both --perl and \
             --prefix"
        );
    };

    let options = args.configure_options(identity.is_devel);
    // The crate makes links whenever it sees this.
    let has_links = options.iter().any(|option| option.contains("usedevel"));
    let jobs = args.jobs.map(NonZeroUsize::get);
    let test = Some(args.test);
    let _reserved = Reserved::new(&to.prefix)?;
    let built = perlbuild::configured(&to.prefix, options, jobs, test, cx.patch_perl)
        .install_from_source(&src)
        .with_context(|| {
            let mut message = format!("building perl from {} failed", src.display());
            if fs::read_dir(&to.prefix).is_ok_and(|mut entries| entries.next().is_some()) {
                message += &format!(
                    "; {} is incomplete, and has to be removed to try again",
                    to.prefix.display()
                );
            }
            message
        })?;
    let bin = built.bin_dir();
    if args.wants_symlinks(identity.is_devel) {
        symlink_devel_executables(&bin).context("could not link development executables")?;
    } else if has_links {
        remove_devel_links(&bin).context("could not remove links to development executables")?;
    }

    let how = || {
        format!(
            "the perl in {} was not registered; `upt perl register` can do that",
            to.prefix.display()
        )
    };
    let perl = verify(&built, identity.version).with_context(how)?;
    println!("perl installed in {}", to.prefix.display());
    // Not with what is set for another perl.
    let make = super::config_make(&perl, |command| built.apply_env(command)).with_context(how)?;
    super::register(cx, &perl, &to.name, Some(make), None, Vec::new()).with_context(how)?;
    Ok(())
}

/// The tarball of the `source`, which is downloaded unless it is local, and what version a
/// release on CPAN has.
fn tarball(
    cx: &crate::Cx,
    args: &BuildArgs,
    source: &Source,
    work: &Work,
) -> Result<(PathBuf, Option<String>)> {
    let url = match source {
        Source::Tarball(path) => return Ok((path.clone(), None)),
        Source::Blead => Some(BLEAD_URL.to_string()),
        Source::Url(url) => Some(url.clone()),
        Source::Version(_) => None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime")?;
    runtime.block_on(async {
        let client = metacpan_api(cx)?;
        let (url, release) = match (url, source) {
            (None, Source::Version(version)) => {
                let releases = PerlReleases::with_client(client.clone());
                let release = releases.find(version).await?;
                // The crate takes another one if there is none by that name.
                if parse_version(version).is_some() && release.version != *version {
                    bail!("there is no perl {version} on CPAN");
                }
                log::info!("perl {version} is {}", release.download_url);
                // It becomes part of a path, like the one that was asked for.
                let Source::Version(found) = Source::new(&release.version)? else {
                    bail!("{} is not a version", release.version);
                };
                (release.download_url, Some(found))
            }
            (url, _) => (url.expect("only a version has none"), None),
        };
        if let Some(release) = &release {
            args.check(cx, Some(release))?;
        }
        let dir = work.dir(args.tarball_dir.as_ref(), "tarball")?;
        let name = file_name(&url);
        // What it is called does not matter to unpack it.
        let is_safe = |c: char| c.is_ascii_alphanumeric() || "._+-".contains(c);
        let is_name = !name.starts_with('.') && !name.is_empty() && name.chars().all(is_safe);
        let path = dir.join(if is_name { &name } else { "perl-source" });
        log::info!("downloading {} to {}", url_redact(&url), path.display());
        let bytes = fetch(client.http(), &url).await?;
        fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
        Ok((path, release))
    })
}

/// Remove the links in `bin` that [`symlink_devel_executables`] makes. Everything in there is
/// from the installation that was just done.
fn remove_devel_links(bin: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(bin)? {
        let entry = entry?;
        if !entry.file_type()?.is_symlink() {
            continue;
        }
        let target = fs::read_link(entry.path())?;
        let (name, target) = (entry.file_name(), target.to_string_lossy().into_owned());
        let version = target.strip_prefix(&*name.to_string_lossy());
        if version.is_some_and(|version| version.starts_with("5.")) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The executable of a perl that was `built`. Fail unless it runs, and is of this `version`.
fn verify(built: &Built, version: Option<[u32; 3]>) -> Result<PathBuf> {
    let mut perl = built.perl();
    if !perl.exists()
        && let Some(version) = version
    {
        let name = format!("perl{}{}", dotted(version), std::env::consts::EXE_SUFFIX);
        perl = built.bin_dir().join(name);
    }
    if !perl.is_file() {
        bail!("there is no perl in {}", built.bin_dir().display());
    }
    let mut command = Command::new(&perl);
    command.args(["-e", r#"printf "%.6f", $]"#]);
    built.apply_env(&mut command);
    let output = command
        .output()
        .with_context(|| format!("running {}", perl.display()))?;
    if !output.status.success() {
        bail!(
            "{} does not run ({}): {}",
            perl.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if let Some([revision, major, minor]) = version {
        let expected = format!("{revision}.{major:03}{minor:03}");
        if found != expected {
            bail!("{} is version {found}, and not {expected}", perl.display());
        }
    }
    Ok(perl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: BuildArgs,
    }

    fn parse(args: &[&str]) -> Result<BuildArgs, clap::Error> {
        let argv = [&["build"], args].concat();
        <Cli as clap::Parser>::try_parse_from(argv).map(|cli| cli.args)
    }

    #[test]
    fn configure_options_keep_their_order_in_every_form() {
        let args = parse(&[
            "-Dusethreads",
            "5.42.0",
            "-U",
            "useshrplib",
            "-D",
            "cc=ccache gcc",
            "-Accflags=-O3",
            "-D=optimize=-g",
            "-A",
            "append:ldflags= -L/x",
            "-Dusethreads=n",
        ])
        .unwrap();
        let expected = [
            "-Dusethreads",
            "-Uuseshrplib",
            "-Dcc=ccache gcc",
            "-Accflags=-O3",
            "-Doptimize=-g",
            "-Aappend:ldflags= -L/x",
            "-Dusethreads=n",
        ];
        assert_eq!(args.configure.0, expected);
        let all = args.configure_options(false);
        assert_eq!(all[0], "-de");
        assert_eq!(all[1..], expected);

        let args = parse(&["5.42.0", "--no-man", "-Duse64bitall"]).unwrap();
        let expected = ["-de", "-Duse64bitall", "-Dman1dir=none", "-Dman3dir=none"];
        assert_eq!(args.configure_options(false), expected);
        assert!(parse(&["5.42.0", "-D"]).is_err());
        assert!(parse(&["5.42.0", "--", "-Dusethreads"]).is_err());
    }

    #[test]
    fn configure_cannot_install_anything_elsewhere() {
        let prefix = Path::new("/opt/perl/x");
        for good in [
            "-Dusethreads",
            "-Uuseshrplib",
            "-Accflags=-O3",
            "-Aprepend:libswanted=a:b=c",
            "-Dcc=gcc -Dprefix=/x",
            "-Dman1dir=none",
            "-Dman3dir=",
            "-Dvendorprefix=/opt/perl/x",
            "-Dsitelib=/opt/perl/x/lib/site",
            "-Uinstallusrbinperl",
            "-Dotherlibdirs=/usr/share/x",
            "-Dinc_version_list=none",
            "-Dbincompat5005",
        ] {
            assert!(check_option(good, Some(prefix)).is_ok(), "{good}");
            assert!(check_option(good, None).is_ok(), "{good}");
        }
        // Whatever the prefix is.
        for bad in [
            "-Dprefix=/opt/perl/x",
            "-Dprefix",
            "-Uprefix",
            "-Dprefixexp=/y",
            "-Aprefix=/y",
            "-Aprepend:prefix=/y",
            "-Dinstallprefix=/y",
            "-Dinstallprefixexp=/y",
            "-Dinstallbin=/y",
            "-Dinstallprivlib=/y",
            "-Dinstallusrbinperl",
            "-Dinitialinstalllocation=/y",
            "-Dinstallstyle=../y",
            "-Dbinexp=/opt/perl/x/bin",
            "-Dsitelibexp=/y",
            "-Aprivlib=/../../y",
            "-Uarchlib",
            "-Aeval:foo=`prefix=/y`",
            "-Aeval:scriptdir=/y",
            "-Dfoo;prefix=/y",
            "-D prefix=/y",
            "-Dx=1\nprefix=/y",
            "-D=x",
        ] {
            assert!(check_option(bad, None).is_err(), "{bad}");
        }
        for bad in [
            "-Dbin=/usr/bin",
            "-Dscriptdir=/usr/bin",
            "-Dprivlib=/y",
            "-Darchlib=/y",
            "-Dsiteprefix=/usr",
            "-Dsitelib=/y",
            "-Dsitearch=/y",
            "-Dsitebin=/y",
            "-Dsitescript=/y",
            "-Dvendorprefix=/usr",
            "-Dvendorlib=/y",
            "-Dman1dir=/y",
            "-Dsiteman3dir=/y",
            "-Dhtml1dir=/y",
            "-Dvendorhtml3dir=/y",
            "-Dsitelib_stem=/y",
            // These only look like they are inside.
            "-Dbin=/opt/perl/xy/bin",
            "-Dbin=/opt/perl/x/../y",
            "-Dbin=bin",
            "-Dbin=~/bin",
            "-Dbin=$prefix/bin",
        ] {
            let err = check_option(bad, Some(prefix)).unwrap_err().to_string();
            assert!(err.contains("outside of /opt/perl/x"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_prefix_is_only_reserved_once() {
        let base = std::env::temp_dir().join(format!("upt-perl-reserve-{}", std::process::id()));
        let prefix = base.join("a/b");
        let reserved = Reserved::new(&prefix).unwrap();
        assert!(prefix.is_dir());
        let err = Reserved::new(&prefix).err().unwrap().to_string();
        assert!(err.contains("already exists (it is empty"), "{err}");
        // It is not left if nothing was installed, and otherwise not removed.
        drop(reserved);
        assert!(!prefix.exists());
        let reserved = Reserved::new(&prefix).unwrap();
        fs::write(prefix.join("perl"), "").unwrap();
        drop(reserved);
        assert!(prefix.join("perl").exists());
        let err = Reserved::new(&prefix).err().unwrap().to_string();
        assert!(err.contains("already exists;"), "{err}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn options_that_exclude_each_other() {
        for both in [
            ["--test", "--no-test"],
            [
                "--symlink-devel-executables",
                "--no-symlink-devel-executables",
            ],
        ] {
            let err = parse(&["5.42.0", both[0], both[1]]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        for jobs in [&["-j4"][..], &["-j", "4"], &["--jobs", "4"], &["--jobs=4"]] {
            let args = parse(&[&["5.42.0"], jobs].concat()).unwrap();
            assert_eq!(args.jobs.map(NonZeroUsize::get), Some(4));
        }
        assert!(parse(&["5.42.0", "-j0"]).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn development_releases_have_other_defaults() {
        for (args, is_devel, links, has_usedevel) in [
            (&[][..], false, false, false),
            (&[], true, true, true),
            (&["--symlink-devel-executables"], false, true, false),
            (&["--no-symlink-devel-executables"], true, false, true),
            (&["-Dusedevel"], false, true, true),
            (
                &["-Dusedevel", "--no-symlink-devel-executables"],
                false,
                false,
                true,
            ),
        ] {
            let parsed = parse(&[&["x"], args].concat()).unwrap();
            assert_eq!(
                parsed.wants_symlinks(is_devel),
                links,
                "{args:?} {is_devel}"
            );
            let options = parsed.configure_options(is_devel);
            let count = options.iter().filter(|o| *o == USE_DEVEL).count();
            assert_eq!(count, usize::from(has_usedevel), "{args:?} {is_devel}");
        }
        // Whoever says that, means it.
        let options = parse(&["x", "-Uusedevel"]).unwrap().configure_options(true);
        assert_eq!(options, ["-de", "-Uusedevel"]);

        for (version, expected) in [
            ("5.42.0", false),
            ("5.43.5", true),
            ("5.7.0", true),
            ("5.6.1", false),
            ("5.5.0", false),
            ("5.42.0-RC1", false),
            ("5.9.5", true),
        ] {
            assert_eq!(
                is_devel(parse_version(version).unwrap()),
                expected,
                "{version}"
            );
        }
    }

    #[test]
    fn sources_are_told_by_how_they_are_written() {
        let version = |v: &str| Source::Version(v.to_string());
        for (text, expected, name) in [
            ("blead", Source::Blead, Some("blead")),
            ("5.42.0", version("5.42.0"), Some("5.42.0")),
            ("perl-5.42.0-RC1", version("5.42.0-RC1"), Some("5.42.0-RC1")),
            // These have another name than that on CPAN, or could.
            ("5.005_04", version("5.005_04"), None),
            ("5.042000", version("5.042000"), None),
            (
                "https://h/a/perl-5.43.5.tar.xz?x=1",
                Source::Url("https://h/a/perl-5.43.5.tar.xz?x=1".to_string()),
                Some("5.43.5"),
            ),
            (
                "https://h/perl5/archive/abc.tar.gz",
                Source::Url("https://h/perl5/archive/abc.tar.gz".to_string()),
                None,
            ),
        ] {
            let source = Source::new(text).unwrap();
            assert_eq!(source, expected);
            assert_eq!(source.expected().as_deref(), name, "{text}");
        }
        for bad in [
            "",
            "..",
            "latest",
            "5",
            "5.42.0;x",
            "/no/such.tar.gz",
            "none.tar.gz",
            "./src",
        ] {
            assert!(Source::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_version_is_only_safe_if_all_agree() {
        let base = std::env::temp_dir().join(format!("upt-perl-id-{}", std::process::id()));
        let tree = |name: &str, minor: u32| {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            let text = format!(
                "#define PERL_REVISION\t5\t\t/* age */\n#define PERL_VERSION\t{minor}\n\
                 #define PERL_SUBVERSION\t3\n#define PERL_API_VERSION 1\n"
            );
            fs::write(dir.join("patchlevel.h"), text).unwrap();
            dir
        };
        let url = Source::Url(String::new());
        for (name, minor, label, is_devel) in [
            ("perl-5.42.3", 42, Some("5.42.3"), false),
            ("perl-5.42.3-RC2", 42, Some("5.42.3-RC2"), false),
            ("perl-5.43.3", 43, Some("5.43.3"), true),
            // A snapshot, and one that says something else.
            ("perl5-0123abc", 43, None, true),
            ("perl-5.42.3", 41, None, true),
        ] {
            let found = identify(&url, &tree(name, minor), None).unwrap();
            assert_eq!(found.label.as_deref(), label, "{name}");
            assert_eq!(found.is_devel, is_devel, "{name}");
            assert_eq!(found.version, Some([5, minor, 3]));
        }
        let blead = identify(&Source::Blead, &tree("perl5-blead", 44), None).unwrap();
        assert_eq!(
            (blead.label.as_deref(), blead.is_devel),
            (Some("blead"), true)
        );

        let cpan = Source::Version(String::new());
        assert!(identify(&cpan, &tree("perl-x", 42), Some("5.42.3")).is_ok());
        assert!(identify(&cpan, &tree("perl-x", 40), Some("5.42.3")).is_err());
        let old = base.join("perl5.005_04");
        fs::create_dir_all(&old).unwrap();
        let old = identify(&cpan, &old, Some("5.005_04")).unwrap();
        assert_eq!(
            (old.label.as_deref(), old.is_devel),
            (Some("5.005_04"), false)
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_prefix_must_not_exist_or_break_the_build() {
        let base = std::env::temp_dir().join(format!("upt-perl-prefix-{}", std::process::id()));
        fs::create_dir_all(base.join("empty")).unwrap();
        fs::write(base.join("file"), "").unwrap();
        assert!(check_prefix(&base.join("new/deep")).is_ok());
        for bad in ["empty", "file"] {
            let err = check_prefix(&base.join(bad)).unwrap_err().to_string();
            assert!(err.contains("already exists"), "{err}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("nowhere", base.join("link")).unwrap();
            assert!(check_prefix(&base.join("link")).is_err());
            for bad in ["with space", "a$(b)", "a'b"] {
                let err = check_prefix(&base.join(bad)).unwrap_err().to_string();
                assert!(err.contains("cannot be built"), "{err}");
            }
        }
        fs::remove_dir_all(&base).unwrap();
    }
}
