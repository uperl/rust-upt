//! The interactive shell of `upt cpan look`.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

use crate::pathsearch;

/// The shell to use when the environment names none, or none that works.
const FALLBACK: &str = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };

/// Run the user's shell in `dir`, on the same terminal and with the same environment.
///
/// Like [`crate::external::exec`], this replaces the process on Unix, so that the
/// shell alone deals with the terminal and its signals, and its exit status is ours.
/// It only returns there if no shell can be started. Elsewhere it returns the exit
/// code of the shell.
///
/// What is in `dir` is not trusted, so the shell is found from the current directory
/// first, and nothing in `dir` can be run in its place.
pub(super) fn run_in(dir: &Path) -> Result<i32> {
    let shells = candidates(cfg!(windows), |name| std::env::var_os(name));
    for shell in shells {
        let Some(program) = pathsearch::find_program(&shell) else {
            let shell = shell.to_string_lossy();
            eprintln!("warning: could not run {shell}: there is no such executable");
            continue;
        };
        eprintln!("running {} in {}", program.display(), dir.display());
        match run(Command::new(&program).current_dir(dir)) {
            Ok(code) => return Ok(code),
            Err(err) => eprintln!("warning: could not run {}: {err}", program.display()),
        }
    }
    bail!("there is no shell to run in {}", dir.display())
}

/// The shells to try, in order. `SHELL` can be set on Windows too, by Git Bash for
/// one, and then it says more than `COMSPEC`, which always is.
fn candidates(windows: bool, env: impl Fn(&str) -> Option<OsString>) -> Vec<OsString> {
    let names: &[&str] = if windows {
        &["SHELL", "COMSPEC"]
    } else {
        &["SHELL"]
    };
    let mut shells: Vec<OsString> = names
        .iter()
        .filter_map(|name| env(name))
        .filter(|shell| !shell.is_empty())
        .collect();
    shells.push(FALLBACK.into());
    shells.dedup();
    shells
}

#[cfg(unix)]
fn run(command: &mut Command) -> io::Result<i32> {
    use std::os::unix::process::CommandExt;
    // `exec` only returns if it failed.
    Err(command.exec())
}

#[cfg(not(unix))]
fn run(command: &mut Command) -> io::Result<i32> {
    #[cfg(windows)]
    ignore_ctrl_c();
    Ok(command.status()?.code().unwrap_or(1))
}

/// Leave Ctrl-C to the shell, rather than exit while that is still running. Unlike
/// ignoring it with no handler, this is not inherited by the shell.
#[cfg(windows)]
fn ignore_ctrl_c() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::core::BOOL;

    unsafe extern "system" fn handled(_: u32) -> BOOL {
        1
    }
    // SAFETY: the handler is a function that does nothing, so it can run at any time.
    unsafe {
        SetConsoleCtrlHandler(Some(handled), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shells(windows: bool, env: &[(&str, &str)]) -> Vec<OsString> {
        candidates(windows, |name| {
            let (_, value) = env.iter().find(|(key, _)| *key == name)?;
            Some(value.into())
        })
    }

    #[test]
    fn the_shell_comes_from_the_environment() {
        let env = [("SHELL", "/bin/zsh"), ("COMSPEC", r"C:\cmd.exe")];
        assert_eq!(shells(false, &env), ["/bin/zsh", FALLBACK]);
        assert_eq!(shells(true, &env), ["/bin/zsh", r"C:\cmd.exe", FALLBACK]);
        assert_eq!(shells(true, &env[1..]), [r"C:\cmd.exe", FALLBACK]);
    }

    #[test]
    fn there_is_always_a_shell() {
        for windows in [false, true] {
            assert_eq!(shells(windows, &[]), [FALLBACK]);
            assert_eq!(shells(windows, &[("SHELL", "")]), [FALLBACK]);
            assert_eq!(shells(windows, &[("SHELL", FALLBACK)]), [FALLBACK]);
        }
    }
}
