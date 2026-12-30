//! Executing an external `upt-<name>` subcommand.

use std::path::Path;
use std::process::Command;

use anyhow::{Result, anyhow};

use crate::{CONFIG_VARIABLE, Cx};

/// Run an external subcommand, forwarding `args`.
///
/// On Unix this replaces the current process image (so signals and exit status
/// pass straight through); elsewhere it spawns a child, waits, and returns its
/// exit code.
///
/// The child inherits two environment variables, mirroring how `cargo` exposes
/// `CARGO` to its subcommands:
///
/// * `UPT` — the path to this executable
/// * `UPT_CONFIG` — the config file path in effect. If it runs `upt`, that takes the same
///   one then, wherever that is. There is none if there is no such file, which is only so for
///   the default one: `upt` would insist on it, and finds that by itself.
pub fn exec(cx: &Cx, program: &Path, args: &[String]) -> Result<i32> {
    let mut command = Command::new(program);
    command.args(args);
    if let Ok(exe) = std::env::current_exe() {
        command.env("UPT", exe);
    }
    match std::path::absolute(&cx.config_path) {
        Ok(path) if cx.config_is_explicit || path.exists() => command.env(CONFIG_VARIABLE, path),
        _ => command.env_remove(CONFIG_VARIABLE),
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // `exec` only returns if it failed.
        Err(anyhow!(
            "failed to execute {}: {}",
            program.display(),
            command.exec()
        ))
    }

    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .map_err(|err| anyhow!("failed to execute {}: {err}", program.display()))?;
        Ok(status.code().unwrap_or(1))
    }
}
