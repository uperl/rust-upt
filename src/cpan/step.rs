//! Running the steps of a distribution's build, with their output going to
//! several places as it is written: the logs, the console with `--verbose`, and
//! memory, for the step's JSON.
//!
//! [`Distribution`]'s own `execute_*` methods return the output only once the
//! step is done. The commands here are the same as theirs.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use anyhow::{Context, Result, bail};
use cpan_distribution_build::{BuildTool, Dependencies, Distribution};

/// How a step went.
pub(super) struct Outcome {
    pub status: ExitStatus,
    /// Its standard output and standard error, in the order it wrote them.
    pub output: String,
}

/// The logs that a distribution's steps are written to, and maybe the console.
pub(super) struct Logs {
    /// `<dist>-<version>`.
    label: String,
    /// The distribution's own, in its build directory.
    own: PathBuf,
    /// The one for the whole run.
    run: PathBuf,
    verbose: bool,
}

impl Logs {
    /// Start the log in the build directory `dir`, next to the one for the `run`.
    pub fn create(label: &str, dir: &Path, run: &Path, verbose: bool) -> Result<Self> {
        let own = dir.join("install.log");
        // The archive can have one too. If that is a symbolic link, writing to
        // it would change some other file.
        match fs::remove_file(&own) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                return Err(err).with_context(|| format!("replacing {}", own.display()));
            }
            _ => {}
        }
        File::create_new(&own).with_context(|| format!("creating {}", own.display()))?;
        Ok(Self {
            label: label.to_string(),
            own,
            run: run.to_path_buf(),
            verbose,
        })
    }

    /// The distribution's own log.
    pub fn path(&self) -> &Path {
        &self.own
    }

    /// Run `step` of `dist`. A step that cannot be started is an error, which is
    /// logged too, but one that fails is not.
    pub fn run(&self, dist: &Distribution, step: &str) -> Result<Outcome> {
        let mut tee = Tee::new([&self.own, &self.run], self.verbose)?;
        tee.write(format!("===== {}  {step} =====\n", self.label).as_bytes());
        let ran = command(dist, step)
            .and_then(|command| execute(command, &mut tee))
            .with_context(|| format!("starting the {step} step for {}", self.label));
        match &ran {
            Ok((_, output)) if output.ends_with(b"\n") => {}
            Ok(_) => tee.write(b"\n"),
            Err(err) => tee.write(format!("{err:#}\n").as_bytes()),
        }
        let written = tee.finish();
        let (status, output) = ran?;
        written?;
        Ok(Outcome {
            status,
            output: String::from_utf8_lossy(&output).into_owned(),
        })
    }
}

/// The prerequisites of `dist` once it is configured: from the `MYMETA` file
/// that this normally writes, or else from its `META`.
pub(super) fn prerequisites(dist: &mut Distribution) -> Result<Dependencies> {
    if ["MYMETA.json", "MYMETA.yml"]
        .iter()
        .any(|name| dist.root.join(name).is_file())
    {
        return Ok(Dependencies::from_meta(dist.read_mymeta()?));
    }
    Ok(Dependencies::from_meta(&dist.distribution_meta))
}

/// The command for a `step` of `dist`, which runs in its directory.
fn command(dist: &Distribution, step: &str) -> Result<Command> {
    let tool = dist.build_tool;
    let target = match step {
        "configure" => {
            let mut command = dist.perl.perl_command();
            command.arg(tool.configure_script());
            if dist.pure_perl {
                command.arg(tool.pure_perl_arg());
            }
            return Ok(command);
        }
        "build" => None,
        "test" | "install" => Some(step),
        other => unreachable!("unknown build step {other}"),
    };
    let script = match tool {
        BuildTool::Eumm => "Makefile",
        BuildTool::ModuleBuild => "Build",
    };
    if !dist.root.join(script).is_file() {
        bail!("the configure step did not write {script}");
    }
    let mut command = match tool {
        BuildTool::Eumm => dist.perl.make_command()?,
        BuildTool::ModuleBuild => dist.perl.perl_command(),
    };
    if tool == BuildTool::ModuleBuild {
        command.arg(script);
    }
    command.args(target);
    Ok(command)
}

/// Run `command`, passing on what it writes as soon as it does.
fn execute(mut command: Command, tee: &mut Tee) -> Result<(ExitStatus, Vec<u8>)> {
    // One pipe for both streams keeps them in order.
    let (mut reader, writer) = io::pipe().context("creating a pipe")?;
    command.stdout(writer.try_clone().context("creating a pipe")?);
    command.stderr(writer);
    let mut child = command
        .spawn()
        .with_context(|| format!("running {}", command.get_program().display()))?;
    // This has the ends of the pipe that would keep it from ending.
    drop(command);

    let mut output = Vec::new();
    // Not by line: a prompt has no line end.
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                output.extend_from_slice(&chunk[..n]);
                tee.write(&chunk[..n]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err).context("reading its output"),
        }
    }
    let status = child.wait().context("waiting for it to finish")?;
    Ok((status, output))
}

/// Writes to logs and maybe the console. A problem with that does not disturb
/// the step that is running: one with a log is reported by [`Tee::finish`], and
/// one with the console only ends the output there.
struct Tee {
    logs: Vec<(PathBuf, File)>,
    failed: Option<anyhow::Error>,
    console: bool,
}

impl Tee {
    fn new(paths: [&PathBuf; 2], console: bool) -> Result<Self> {
        let mut logs = Vec::new();
        for path in paths {
            let file = File::options()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening {}", path.display()))?;
            logs.push((path.clone(), file));
        }
        Ok(Self {
            logs,
            failed: None,
            console,
        })
    }

    fn write(&mut self, bytes: &[u8]) {
        // Standard error, so that standard output is the same as without it.
        if self.console && io::stderr().write_all(bytes).is_err() {
            self.console = false;
        }
        let failed = &mut self.failed;
        self.logs.retain_mut(|(path, file)| {
            let Err(err) = file.write_all(bytes) else {
                return true;
            };
            let context = format!("writing {}", path.display());
            failed.get_or_insert(anyhow::Error::new(err).context(context));
            false
        });
    }

    fn finish(self) -> Result<()> {
        self.failed.map_or(Ok(()), Err)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_log_in_the_archive_is_replaced_and_not_followed() {
        let name = format!("upt-step-log-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("precious");
        fs::write(&other, "precious").unwrap();
        std::os::unix::fs::symlink(&other, dir.join("install.log")).unwrap();
        let logs = Logs::create("Acme-1.0", &dir, &dir.join("run.log"), false).unwrap();
        let mut tee = Tee::new([&logs.own, &logs.run], false).unwrap();
        tee.write(b"output");
        tee.finish().unwrap();
        assert_eq!(fs::read_to_string(&other).unwrap(), "precious");
        for log in [logs.path(), &logs.run] {
            assert_eq!(fs::read_to_string(log).unwrap(), "output");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
