//! `upt` — a cargo/git-style command multiplexer.
//!
//! Built-in subcommands are handled directly; anything else is dispatched to an
//! executable named `upt-<name>` found on `PATH`, so `upt foo` runs `upt-foo`.

use std::ffi::OsString;
use std::io::{ErrorKind, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};

mod commands;
mod config;
mod config_file;
mod cpan;
mod cpantesters;
mod db;
mod dist;
mod external;
mod json;
mod metacpan;
mod minicpan;
mod patchperl;
mod paths;
mod pathsearch;
mod perl;
mod perlbuild;
mod style;

use config::{ColorChoice, Config, Cpan, CpanTesters, DistPrefer, PatchPerlMode, PerlSection};
use style::Style;

/// Prefix for external subcommand executables: `upt foo` -> `upt-foo`.
pub const EXTERNAL_PREFIX: &str = "upt-";

/// Context shared with every subcommand.
pub struct Cx {
    pub style: Style,
    /// The effective color choice (`--color` over `global.color`), before it is
    /// resolved against a specific stream. Subcommands with their own output
    /// styling (e.g. `metacpan`) fall back to this when not given `--color`.
    pub color: ColorChoice,
    pub config_path: PathBuf,
    pub cache_dir: Option<PathBuf>,
    /// Location of the user SQLite database. `None` only when the platform data
    /// directory cannot be determined. The file itself is not created until a
    /// subcommand calls [`Cx::open_db`].
    pub database_path: Option<PathBuf>,
    /// `perlbuild.patch-perl` from the config: how `upt perlbuild` applies
    /// Devel::PatchPerl fix-ups.
    pub patch_perl: PatchPerlMode,
    /// `dist.prefer` from the config: which build tool `upt dist` prefers for a
    /// dual-config distribution, unless `--prefer` overrides it.
    pub dist_prefer: DistPrefer,
    /// The `[cpan]` config section: where `upt cpan install` fetches releases
    /// from and the mirror / MetaCPAN base URLs it uses.
    pub cpan: Cpan,
    /// The `[cpantesters]` config section: what to report to CPAN Testers, and as whom.
    pub cpantesters: CpanTesters,
    /// The `[perl]` config section: named `perl-wrapper` configurations and the
    /// default one, used by `upt perl exec`.
    pub perl: PerlSection,
}

impl Cx {
    /// Open the user database, creating the file and its parent directory on
    /// first use. Each caller migrates its own tables with [`db::migrate`];
    /// there is no shared schema.
    pub fn open_db(&self) -> Result<rusqlite::Connection> {
        let path = self
            .database_path
            .as_deref()
            .context("could not determine the user data directory for the database")?;
        db::open(path)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(err) => {
            eprintln!("{}: {err:#}", error_prog());
            ExitCode::from(1)
        }
    }
}

/// The name to prefix an error with: the drop-in replacement's own name when
/// `upt` was invoked under it (a symlink or copy), otherwise `upt`.
fn error_prog() -> String {
    std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_stem)
        .and_then(|stem| stem.to_str())
        .filter(|name| commands::find_by_legacy_name(name).is_some())
        .map_or_else(|| "upt".to_string(), str::to_owned)
}

fn run() -> Result<i32> {
    let raw: Vec<String> = std::env::args().collect();

    // Invoked under the name of a command that a drop-in replacement stands in
    // for (a symlink or copy of the `upt` binary, e.g. named `perl-build`): run
    // that subcommand directly, forwarding every argument.
    if let Some(program) = raw.first()
        && let Some(name) = Path::new(program)
            .file_stem()
            .and_then(|stem| stem.to_str())
        && let Some(builtin) = commands::find_by_legacy_name(name)
    {
        let cx = build_cx(None, None, asks_for_help(&raw[1..]))?;
        return (builtin.run)(&cx, &raw[1..]);
    }

    let cli = Cli::parse(raw.into_iter().skip(1))?;

    if cli.show_version {
        println!("upt {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }

    // Completion scripts come from the CLI definition alone: answer before
    // loading (or creating) the config, so they work in any environment.
    if cli.subcommand.as_deref() == Some("completions") {
        return commands::completions::run_standalone(&cli.args);
    }

    let is_help = match cli.subcommand.as_deref() {
        None | Some("help") => true,
        Some(name) => commands::find(name).is_some() && asks_for_help(&cli.args),
    };
    let cx = build_cx(cli.config, cli.color, is_help)?;

    let Some(name) = cli.subcommand else {
        // No command given: usage to stderr, non-zero exit.
        eprint!("{}", commands::help::general(&cx));
        return Ok(2);
    };

    if let Some(builtin) = commands::find(&name) {
        return (builtin.run)(&cx, &cli.args);
    }

    match pathsearch::find_external(&name) {
        Some(path) => external::exec(&cx, &path, &cli.args),
        None => bail!("'{name}' is not a upt command; see 'upt help'"),
    }
}

/// The environment variable that names a config file. It is also set for external commands:
/// see [`external::exec`].
const CONFIG_VARIABLE: &str = "UPT_CONFIG";

/// The config file to use, and what says so.
#[derive(Debug, PartialEq, Eq)]
enum ConfigFile {
    /// One that was asked for, and by what. It has to be there.
    Explicit(PathBuf, &'static str),
    /// The one for this platform. It is made on the first run.
    Default(PathBuf),
}

impl ConfigFile {
    /// `option` is the value of `--config`, and `variable` that of [`CONFIG_VARIABLE`].
    fn choose(option: Option<PathBuf>, variable: Option<OsString>) -> Result<Self> {
        let explicit = option
            .map(|path| (path, "--config"))
            .or_else(|| variable.map(|path| (PathBuf::from(path), CONFIG_VARIABLE)));
        match explicit {
            Some((path, source)) if path.as_os_str().is_empty() => {
                bail!("{source} is empty, and not the path of a config file")
            }
            Some((path, source)) => Ok(ConfigFile::Explicit(path, source)),
            None => Ok(ConfigFile::Default(paths::config_file()?)),
        }
    }

    fn load(self) -> Result<(PathBuf, Config)> {
        let path = match self {
            ConfigFile::Explicit(path, source) => {
                // Anything else that is wrong with it is noticed when it is read.
                if std::fs::metadata(&path).is_err_and(|err| err.kind() == ErrorKind::NotFound) {
                    bail!(
                        "the config file {} does not exist (from {source})",
                        path.display()
                    );
                }
                path
            }
            // First run: drop a starter config file at the default location so the
            // user has something to edit. Best effort — a failure here is not fatal,
            // `Config::load` just falls back to the defaults.
            ConfigFile::Default(path) => {
                let _ = config_file::create_default(&path);
                path
            }
        };
        let config = Config::load(&path)?;
        Ok((path, config))
    }
}

/// Whether `args`, those of a built-in, ask for its help. That is so before a `--`, which is
/// for what is passed on to something else.
fn asks_for_help(args: &[String]) -> bool {
    let mut args = args.iter().take_while(|arg| *arg != "--");
    args.any(|arg| arg == "-h" || arg == "--help")
}

/// Assemble the shared [`Cx`]: find the config file and load it, ensure the cache directory
/// exists, and resolve the database path. `config_override` / `color_override` are the values
/// from `upt`'s own `--config` / `--color`, absent when a drop-in replacement was invoked under
/// its own name. If this is only for some help, `is_help`, a config file that is not there does
/// not matter.
fn build_cx(
    config_override: Option<PathBuf>,
    color_override: Option<ColorChoice>,
    is_help: bool,
) -> Result<Cx> {
    let variable = std::env::var_os(CONFIG_VARIABLE);
    let (config_path, config) = match ConfigFile::choose(config_override, variable) {
        Ok(ConfigFile::Explicit(path, _)) if is_help && !path.exists() => (path, Config::default()),
        Err(_) if is_help => (paths::config_file()?, Config::default()),
        file => file?.load()?,
    };

    // Best effort: make sure the cache directory exists so plugins and the
    // user can rely on it.
    let cache_dir = paths::cache_dir().ok();
    if let Some(dir) = &cache_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    // Resolved eagerly so `upt help` can show it, but the file is only created
    // when a subcommand actually calls `cx.open_db()`.
    let database_path = paths::database_file().ok();

    let choice = color_override.unwrap_or(config.global.color);
    Ok(Cx {
        style: Style::new(style::resolve(choice, std::io::stdout().is_terminal())),
        color: choice,
        config_path,
        cache_dir,
        database_path,
        patch_perl: config.perlbuild.patch_perl,
        dist_prefer: config.dist.prefer,
        cpan: config.cpan,
        cpantesters: config.cpantesters,
        perl: config.perl,
    })
}

/// The parsed top-level command line: global options up to the first bare word,
/// then that word as the subcommand and everything after it as its arguments.
struct Cli {
    color: Option<ColorChoice>,
    config: Option<PathBuf>,
    subcommand: Option<String>,
    args: Vec<String>,
    show_version: bool,
}

impl Cli {
    fn parse(raw: impl Iterator<Item = String>) -> Result<Cli> {
        let raw: Vec<String> = raw.collect();
        let mut cli = Cli {
            color: None,
            config: None,
            subcommand: None,
            args: Vec::new(),
            show_version: false,
        };
        let mut want_help = false;
        let mut i = 0;

        while i < raw.len() {
            let arg = &raw[i];
            i += 1;
            match arg.as_str() {
                "--" => {
                    if i < raw.len() {
                        cli.subcommand = Some(raw[i].clone());
                        cli.args.extend_from_slice(&raw[i + 1..]);
                    }
                    break;
                }
                "-h" | "--help" => want_help = true,
                "-V" | "--version" => cli.show_version = true,
                "--color" => {
                    let value = raw.get(i).ok_or_else(|| {
                        anyhow!("--color requires a value: always, never, or auto")
                    })?;
                    cli.color = Some(parse_color(value)?);
                    i += 1;
                }
                _ if arg.starts_with("--color=") => {
                    cli.color = Some(parse_color(&arg["--color=".len()..])?);
                }
                "--config" => {
                    let value = raw
                        .get(i)
                        .ok_or_else(|| anyhow!("--config requires a file path"))?;
                    cli.config = Some(PathBuf::from(value));
                    i += 1;
                }
                _ if arg.starts_with("--config=") => {
                    cli.config = Some(PathBuf::from(&arg["--config=".len()..]));
                }
                _ if arg.starts_with('-') && arg != "-" => {
                    bail!("unrecognized option '{arg}'; try 'upt help'");
                }
                _ => {
                    cli.subcommand = Some(arg.clone());
                    cli.args.extend_from_slice(&raw[i..]);
                    break;
                }
            }
        }

        if want_help && !cli.show_version {
            // `upt -h [topic]` is an alias for `upt help [topic]`.
            let mut help_args = Vec::new();
            if let Some(name) = cli.subcommand.take() {
                help_args.push(name);
            }
            help_args.append(&mut cli.args);
            cli.subcommand = Some("help".to_string());
            cli.args = help_args;
        }

        Ok(cli)
    }
}

fn parse_color(value: &str) -> Result<ColorChoice> {
    match value {
        "always" => Ok(ColorChoice::Always),
        "never" => Ok(ColorChoice::Never),
        "auto" => Ok(ColorChoice::Auto),
        other => bail!("invalid --color value '{other}'; expected always, never, or auto"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse(args.iter().map(|s| s.to_string())).unwrap()
    }

    #[test]
    fn bare_invocation_has_no_subcommand() {
        let cli = parse(&[]);
        assert!(cli.subcommand.is_none());
    }

    #[test]
    fn splits_subcommand_and_forwards_rest_verbatim() {
        let cli = parse(&["which", "--weird", "foo"]);
        assert_eq!(cli.subcommand.as_deref(), Some("which"));
        assert_eq!(cli.args, vec!["--weird", "foo"]);
    }

    #[test]
    fn global_options_before_subcommand() {
        let cli = parse(&["--color", "never", "--config=/tmp/c.toml", "help", "which"]);
        assert_eq!(cli.color, Some(ColorChoice::Never));
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/c.toml")));
        assert_eq!(cli.subcommand.as_deref(), Some("help"));
        assert_eq!(cli.args, vec!["which"]);
    }

    #[test]
    fn dash_h_is_help_alias() {
        let cli = parse(&["-h", "which"]);
        assert_eq!(cli.subcommand.as_deref(), Some("help"));
        assert_eq!(cli.args, vec!["which"]);
    }

    #[test]
    fn double_dash_forces_subcommand() {
        let cli = parse(&["--", "--color", "x"]);
        assert_eq!(cli.subcommand.as_deref(), Some("--color"));
        assert_eq!(cli.args, vec!["x"]);
    }

    #[test]
    fn unknown_global_option_errors() {
        assert!(Cli::parse(["--nope".to_string()].into_iter()).is_err());
    }

    #[test]
    fn the_option_is_before_the_environment_and_that_before_the_default() {
        let option = || Some(PathBuf::from("/o.toml"));
        let variable = || Some(OsString::from("/v.toml"));
        let choose = |option, variable| ConfigFile::choose(option, variable).unwrap();
        let by_option = ConfigFile::Explicit(PathBuf::from("/o.toml"), "--config");
        assert_eq!(choose(option(), variable()), by_option);
        assert_eq!(choose(option(), None), by_option);
        // An empty one does not matter then.
        assert_eq!(choose(option(), Some(OsString::new())), by_option);
        let by_variable = ConfigFile::Explicit(PathBuf::from("/v.toml"), "UPT_CONFIG");
        assert_eq!(choose(None, variable()), by_variable);
        assert!(matches!(choose(None, None), ConfigFile::Default(_)));
        for (option, variable, source) in [
            (None, Some(OsString::new()), "UPT_CONFIG"),
            (Some(PathBuf::new()), variable(), "--config"),
        ] {
            let err = ConfigFile::choose(option, variable)
                .unwrap_err()
                .to_string();
            assert!(err.starts_with(&format!("{source} is empty")), "{err}");
        }
    }

    #[test]
    fn help_is_only_asked_for_before_two_dashes() {
        let asks = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            asks_for_help(&args)
        };
        assert!(asks(&["--help"]) && asks(&["install", "-h"]));
        assert!(!asks(&[]) && !asks(&["exec", "--", "--help"]));
    }

    #[test]
    fn bad_color_value_errors() {
        assert!(Cli::parse(["--color=purple".to_string()].into_iter()).is_err());
    }
}
