//! The registry of built-in subcommands.

pub mod completions;
pub mod help;
pub mod which;

use anyhow::Result;

use crate::Cx;

/// A subcommand implemented inside `upt` itself.
pub struct Builtin {
    /// The name the user types: `upt <name>`.
    pub name: &'static str,
    /// One-line description, shown by `upt help`.
    pub summary: &'static str,
    /// For a *legacy drop-in replacement*, the name of the original command it
    /// stands in for. `upt` invoked under this name (a symlink or copy of the
    /// `upt` binary) runs this subcommand directly, and `upt help` lists it
    /// under its own heading. `None` for an ordinary built-in.
    pub legacy_name: Option<&'static str>,
    /// Static help text for `upt help <name>` and `upt <name> --help`, or
    /// `None` for a subcommand with its own argument parser — `upt help <name>`
    /// then just runs it with `--help`.
    pub help: Option<&'static str>,
    /// Entry point. Receives the arguments that follow the subcommand name and
    /// returns the process exit code.
    pub run: fn(&Cx, &[String]) -> Result<i32>,
    /// Whether [`Builtin::run`] with these arguments only shows some help, as its own parser
    /// sees it. That needs no config, unlike anything else it does.
    pub asks_for_help: fn(&[String]) -> bool,
    /// The subcommand's command line as a clap [`clap::Command`] named
    /// [`Builtin::name`], from which `upt completions` generates scripts.
    pub command: fn() -> clap::Command,
}

/// Every built-in. `upt help` sorts these by name for display; the order here
/// is not significant.
pub static BUILTINS: &[Builtin] = &[
    Builtin {
        name: "help",
        summary: "Show help for upt or one of its subcommands",
        legacy_name: None,
        help: Some(help::HELP),
        run: help::run,
        asks_for_help: |_| true,
        command: help::command,
    },
    Builtin {
        name: "completions",
        summary: "Print a shell completion script for upt",
        legacy_name: None,
        help: None,
        run: completions::run,
        asks_for_help: |args| clap_help(completions::command, args),
        command: completions::command,
    },
    Builtin {
        name: "which",
        summary: "Show whether a subcommand is built in or found in PATH",
        legacy_name: None,
        help: Some(which::HELP),
        run: which::run,
        asks_for_help: which::asks_for_help,
        command: which::command,
    },
    Builtin {
        name: "metacpan",
        summary: "Command line interface to the MetaCPAN API",
        legacy_name: None,
        help: None,
        run: crate::metacpan::run,
        asks_for_help: |args| clap_help(crate::metacpan::command, args),
        command: crate::metacpan::command,
    },
    Builtin {
        name: "dist",
        summary: "Step-by-step build and install of an unpacked CPAN distribution",
        legacy_name: None,
        help: None,
        run: crate::dist::run,
        asks_for_help: |args| clap_help(crate::dist::command, args),
        command: crate::dist::command,
    },
    Builtin {
        name: "cpan",
        summary: "Install and test distributions from CPAN by name",
        legacy_name: None,
        help: None,
        run: crate::cpan::run,
        asks_for_help: |args| clap_help(crate::cpan::command, args),
        command: crate::cpan::command,
    },
    Builtin {
        name: "cpantesters",
        summary: "Send saved test reports to CPAN Testers",
        legacy_name: None,
        help: None,
        run: crate::cpantesters::run,
        asks_for_help: |args| clap_help(crate::cpantesters::command, args),
        command: crate::cpantesters::command,
    },
    Builtin {
        name: "minicpan",
        summary: "Create or update a minimal local CPAN mirror",
        legacy_name: None,
        help: None,
        run: crate::minicpan::run,
        asks_for_help: |args| clap_help(crate::minicpan::command, args),
        command: crate::minicpan::command,
    },
    Builtin {
        name: "perl",
        summary: "Build, configure and run perls",
        legacy_name: None,
        help: None,
        run: crate::perl::run,
        asks_for_help: |args| clap_help(crate::perl::command, args),
        command: crate::perl::command,
    },
    Builtin {
        name: "perlbuild",
        summary: "Build and install a perl from source",
        legacy_name: Some("perl-build"),
        help: None,
        run: crate::perlbuild::run,
        asks_for_help: crate::perlbuild::asks_for_help,
        command: crate::perlbuild::command,
    },
    Builtin {
        name: "patchperl",
        summary: "Patch a Perl source tree so it builds on a modern toolchain",
        legacy_name: Some("patchperl"),
        help: None,
        run: crate::patchperl::run,
        asks_for_help: crate::patchperl::asks_for_help,
        command: crate::patchperl::command,
    },
];

/// [`Builtin::asks_for_help`] for one whose `command` is what it parses its arguments with.
fn clap_help(command: fn() -> clap::Command, args: &[String]) -> bool {
    use clap::error::ErrorKind::{DisplayHelp, DisplayHelpOnMissingArgumentOrSubcommand};
    let argv = std::iter::once("upt").chain(args.iter().map(String::as_str));
    let kind = command()
        .try_get_matches_from(argv)
        .map_err(|err| err.kind());
    matches!(
        kind,
        Err(DisplayHelp | DisplayHelpOnMissingArgumentOrSubcommand)
    )
}

/// The names of every built-in, in registry order.
pub fn builtin_names() -> Vec<&'static str> {
    BUILTINS.iter().map(|b| b.name).collect()
}

/// Look up a built-in by the name typed after `upt`.
pub fn find(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

/// Look up a legacy drop-in replacement by the original command name it
/// replaces (the name `upt` may be symlinked/copied to).
pub fn find_by_legacy_name(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.legacy_name == Some(name))
}

/// The legacy drop-in replacements, in registry order.
pub fn drop_in_replacements() -> impl Iterator<Item = &'static Builtin> {
    BUILTINS.iter().filter(|b| b.legacy_name.is_some())
}

/// The ordinary (non-drop-in) built-ins, in registry order.
pub fn ordinary() -> impl Iterator<Item = &'static Builtin> {
    BUILTINS.iter().filter(|b| b.legacy_name.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_is_what_the_parser_takes_for_it() {
        let asks = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            (find(&args[0]).unwrap().asks_for_help)(&args[1..])
        };
        for args in [
            &["help"][..],
            &["help", "cpan"],
            &["which", "--all", "-h"],
            &["completions", "-h"],
            &["cpan", "--help"],
            &["cpan", "help"],
            &["cpan", "help", "install"],
            &["cpan", "install", "Moo", "-h"],
            &["perl", "help", "build"],
            &["perl"],
            &["perl", "build", "--help"],
            &["dist", "help"],
            &["metacpan", "--help"],
            &["cpantesters", "submit", "--help"],
            &["minicpan", "-h"],
            &["perlbuild", "-h"],
            &["perlbuild", "-j2", "--help", "5.42.0", "/x"],
            &["patchperl", "--help"],
            &["patchperl", "--he"],
        ] {
            assert!(asks(args), "{args:?}");
        }
        for args in [
            &["which", "cpan"][..],
            &["cpan", "install", "Moo"],
            &["perl", "list"],
            // It is the value of something, or for something else.
            &["perlbuild", "--build-dir", "--help", "5.42.0", "/x"],
            &["perlbuild", "-D", "-h", "5.42.0", "/x"],
            &["perlbuild", "5.42.0", "/x", "--", "--help"],
            &["perl", "build", "5.42.0", "-D", "--help"],
            &["perl", "build", "5.42.0", "-A-h"],
            &["perl", "exec", "--", "--help"],
            &["cpan", "install", "--", "--help"],
            &["patchperl", "--", "--help"],
            &["patchperl", "--help", "--nohelp"],
            &["cpan", "install", "help"],
            &["minicpan"],
            // These are none, so it is not for the config to make up for it.
            &["perl", "nope", "--help"],
            &["perlbuild", "-j", "--help"],
            &["perlbuild"],
        ] {
            assert!(!asks(args), "{args:?}");
        }
    }
}
