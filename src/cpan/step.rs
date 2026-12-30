//! Running the steps of a distribution's build, with their output going to
//! several places as it is written: the logs, the console with `--verbose`, and
//! memory, for the step's JSON.
//!
//! [`Distribution`]'s own `execute_*` methods return the output only once the
//! step is done. The commands here are the same as theirs, but for what [`Mode`] adds.

use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use cpan_distribution_build::{BuildTool, Dependencies, Distribution};

use super::metadata;
use super::static_install::StaticInstall;

/// What the steps have to do with who runs `upt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Mode {
    /// Show the output of each step as it runs.
    verbose: bool,
    /// Let the steps ask for input.
    interactive: bool,
    /// Tell the steps that this is for CPAN Testers smoking.
    smoke: bool,
}

/// What `ExtUtils::MakeMaker`, `Module::Build` and others look at to not ask anything, and
/// to use their defaults.
const NONINTERACTIVE: [&str; 2] = ["NONINTERACTIVE_TESTING", "PERL_MM_USE_DEFAULT"];

impl Mode {
    /// What is asked for has to be seen, so `interactive` implies `verbose`.
    pub fn new(verbose: bool, interactive: bool) -> Self {
        Mode {
            verbose: verbose || interactive,
            interactive,
            smoke: false,
        }
    }

    /// The same, but for smoking or not. That does not change whether the steps can ask.
    pub fn with_smoke(self, smoke: bool) -> Self {
        Mode { smoke, ..self }
    }

    /// Have `command` ask for input, or not, and tell it if this is for smoking. What
    /// neither is about is left alone in its environment, whatever that has.
    fn apply(self, command: &mut Command) {
        if self.interactive {
            command.stdin(Stdio::inherit());
        } else {
            command.stdin(Stdio::null());
            command.envs(NONINTERACTIVE.map(|name| (name, "1")));
        }
        if self.smoke {
            command.env("AUTOMATED_TESTING", "1");
        }
    }

    /// What to add to the message about a step that failed.
    pub fn hint(self) -> &'static str {
        if self.interactive {
            ""
        } else {
            " (it cannot ask for input; if it has to, use --interactive)"
        }
    }
}

/// How a step went.
pub(super) struct Outcome {
    pub status: ExitStatus,
    /// Its standard output and standard error, in the order it wrote them.
    pub output: String,
    /// What to add to the message if it failed.
    pub hint: &'static str,
    /// How long it took.
    pub seconds: f64,
}

/// The logs that a distribution's steps are written to, and maybe the console.
pub(super) struct Logs {
    /// `<dist>-<version>`.
    pub label: String,
    /// What this build's files are named after, and how the logs refer to it. It
    /// is the label, except for the second build of a release in a run.
    pub name: String,
    /// The distribution's own, where its build has no reason to touch it.
    own: PathBuf,
    /// A copy of that in the build directory, which the build can overwrite,
    /// remove or replace. There is none in a directory that is the user's.
    copy: Option<PathBuf>,
    /// Whether there is one, and it could be written the last time.
    copied: Cell<bool>,
    /// The one for the whole run.
    run: PathBuf,
    pub mode: Mode,
    /// A directory with more commands for the steps.
    pub bin: Option<PathBuf>,
}

impl Logs {
    /// Start the logs of the distribution `label` in `run_dir`, next to the one for
    /// the `run`, with a copy in `copy_dir` if that is given.
    pub fn create(
        label: &str,
        name: &str,
        run_dir: &Path,
        run: &Path,
        copy_dir: Option<&Path>,
        mode: Mode,
    ) -> Result<Self> {
        let own = run_dir.join(format!("{name}.install.log"));
        File::create(&own).with_context(|| format!("creating {}", own.display()))?;
        let logs = Self {
            label: label.to_string(),
            name: name.to_string(),
            own,
            copy: copy_dir.map(|dir| dir.join("install.log")),
            copied: Cell::new(copy_dir.is_some()),
            run: run.to_path_buf(),
            mode,
            bin: None,
        };
        logs.publish();
        Ok(logs)
    }

    /// The distribution's log: the one in its build directory, if there is one.
    pub fn path(&self) -> &Path {
        match &self.copy {
            Some(copy) if self.copied.get() => copy,
            _ => &self.own,
        }
    }

    /// Run `step` of `dist`. A step that cannot be started is an error, which is
    /// logged too, but one that fails is not.
    pub fn run(&self, dist: &Distribution, step: &str) -> Result<Outcome> {
        self.run_command(step, command(dist, step))
    }

    /// Run the `command` that is the `step`, if there is one to run.
    pub fn run_command(&self, step: &str, command: Result<Command>) -> Result<Outcome> {
        self.run_with(step, self.mode.hint(), |_| command.map(Some))
    }

    /// Run `step` of a distribution that is installed without its own script.
    pub fn run_static(&self, install: &StaticInstall, step: &str) -> Result<Outcome> {
        const HINT: &str = " (--no-static-install uses its Makefile.PL or Build.PL instead)";
        self.run_with(step, HINT, |output| install.prepare(step, output))
            .with_context(|| format!("{step} failed for {}{HINT}", self.label))
    }

    /// Run a `step`: what `prepare` does, which it tells about in the string it gets, and
    /// then the command that it returns, if any.
    fn run_with(
        &self,
        step: &str,
        hint: &'static str,
        prepare: impl FnOnce(&mut String) -> Result<Option<Command>>,
    ) -> Result<Outcome> {
        // The build of a prerequisite may have run since the last step.
        let mut tee = Tee::new([&self.own, &self.run], self.publish(), self.mode.verbose)?;
        tee.write(format!("===== {}  {step} =====\n", self.name).as_bytes());
        let mut before = String::new();
        let started = Instant::now();
        let command = prepare(&mut before);
        tee.write(before.as_bytes());
        let ran = command
            .and_then(|command| match command {
                Some(mut command) => {
                    self.prepare_environment(&mut command)?;
                    execute(command, &mut tee)
                }
                None => Ok((ExitStatus::default(), Vec::new())),
            })
            .with_context(|| format!("starting the {step} step for {}", self.label));
        match &ran {
            Ok((_, output)) if output.ends_with(b"\n") => {}
            Ok((_, output)) if output.is_empty() && before.ends_with('\n') => {}
            Ok(_) => tee.write(b"\n"),
            Err(err) => tee.write(format!("{err:#}\n").as_bytes()),
        }
        let written = tee.finish();
        self.publish();
        let (status, output) = ran?;
        written?;
        Ok(Outcome {
            status,
            output: before + &String::from_utf8_lossy(&output),
            hint,
            seconds: started.elapsed().as_secs_f64(),
        })
    }

    /// Have `command` run with the environment that the steps have.
    pub fn prepare_environment(&self, command: &mut Command) -> Result<()> {
        self.mode.apply(command);
        if let Some(bin) = &self.bin {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let dirs = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
            let path = std::env::join_paths(dirs).context("adding to the PATH")?;
            command.env("PATH", path);
        }
        Ok(())
    }

    /// Add a `line` that is not from the output of a step to the logs.
    pub fn note(&self, line: &str) -> Result<()> {
        let mut tee = Tee::new([&self.own, &self.run], self.publish(), false)?;
        tee.write(format!("{line}\n").as_bytes());
        tee.finish()
    }

    /// Put a complete copy in the build directory, and open it to add to it.
    /// Failing to is no reason to stop, since the log itself is elsewhere.
    fn publish(&self) -> Option<File> {
        let path = self.copy.as_deref()?;
        let copy = self.try_publish(path);
        // Not again after every step.
        if self.copied.replace(copy.is_ok())
            && let Err(err) = &copy
        {
            eprintln!(
                "warning: could not write {}: {err}; see {}",
                path.display(),
                self.own.display()
            );
        }
        copy.ok()
    }

    fn try_publish(&self, path: &Path) -> io::Result<File> {
        let log = fs::read(&self.own)?;
        // Always a new file, even if what is there is complete: it can be a link,
        // symbolic or hard, and adding to that would change some other file.
        match fs::symlink_metadata(path) {
            // What is in there is not for us to delete.
            Ok(meta) if meta.is_dir() => return Err(ErrorKind::IsADirectory.into()),
            Ok(_) => fs::remove_file(path)?,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut copy = File::create_new(path)?;
        copy.write_all(&log)?;
        Ok(copy)
    }
}

/// The prerequisites of `dist` once it is configured: from the `MYMETA` file
/// that this normally writes, or else from its `META`. It may have neither, and
/// then none are known. A `MYMETA` that is not valid is an error.
pub(super) fn prerequisites(dist: &mut Distribution) -> Result<Dependencies> {
    dist.distribution_mymeta = metadata::read(&dist.root, metadata::MYMETA)?;
    Ok(dist.dependencies())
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
/// one with the copy of a log or the console only ends the output there.
struct Tee {
    logs: Vec<(PathBuf, File)>,
    copy: Option<File>,
    failed: Option<anyhow::Error>,
    console: Option<Box<dyn Write>>,
}

impl Tee {
    fn new(paths: [&PathBuf; 2], copy: Option<File>, console: bool) -> Result<Self> {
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
            copy,
            failed: None,
            // Standard error, so that standard output is the same as without it.
            console: console.then(|| Box::new(io::stderr()) as Box<dyn Write>),
        })
    }

    fn write(&mut self, bytes: &[u8]) {
        let failed = &mut self.failed;
        self.logs.retain_mut(|(path, file)| {
            let Err(err) = file.write_all(bytes) else {
                return true;
            };
            let context = format!("writing {}", path.display());
            failed.get_or_insert(anyhow::Error::new(err).context(context));
            false
        });
        self.copy.take_if(|copy| copy.write_all(bytes).is_err());
        // Last, because it can block, and what the logs do not have by then is
        // lost if that is interrupted.
        self.console
            .take_if(|console| console.write_all(bytes).is_err());
    }

    fn finish(self) -> Result<()> {
        self.failed.map_or(Ok(()), Err)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A console that expects what it is given to be in the logs already.
    struct AfterLogs(Vec<PathBuf>, Vec<u8>);

    impl Write for AfterLogs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1.extend_from_slice(bytes);
            for log in &self.0 {
                assert_eq!(fs::read(log).unwrap(), self.1, "{}", log.display());
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_logs_are_written_before_the_console() {
        let name = format!("upt-step-order-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Acme-1.0")).unwrap();
        let logs = Logs::create(
            "Acme-1.0",
            "Acme-1.0",
            &dir,
            &dir.join("run.log"),
            Some(&dir.join("Acme-1.0")),
            Mode::new(true, false),
        )
        .unwrap();
        let mut tee = Tee::new([&logs.own, &logs.run], logs.publish(), true).unwrap();
        let paths = vec![
            logs.own.clone(),
            logs.copy.clone().unwrap(),
            logs.run.clone(),
        ];
        tee.console = Some(Box::new(AfterLogs(paths, Vec::new())));
        tee.write(b"one\n");
        tee.write(b"two\n");
        assert!(tee.console.is_some());
        tee.finish().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_in_place_of_the_log_is_left_alone() {
        let name = format!("upt-step-dir-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        let copy = dir.join("Acme-1.0/install.log");
        fs::create_dir_all(&copy).unwrap();
        fs::write(copy.join("file"), "precious").unwrap();
        let logs = Logs::create(
            "Acme-1.0",
            "Acme-1.0",
            &dir,
            &dir.join("run.log"),
            Some(&dir.join("Acme-1.0")),
            Mode::new(false, false),
        )
        .unwrap();
        for _ in 0..2 {
            let copy = logs.publish();
            assert!(copy.is_none());
            let mut tee = Tee::new([&logs.own, &logs.run], copy, false).unwrap();
            tee.write(b"output\n");
            tee.finish().unwrap();
        }
        assert_eq!(fs::read_to_string(copy.join("file")).unwrap(), "precious");
        // This is what a failure refers to, and it is complete.
        assert_eq!(logs.path(), logs.own);
        assert_eq!(fs::read_to_string(&logs.own).unwrap(), "output\noutput\n");

        // Once it is gone, the log can be there.
        fs::remove_dir_all(&copy).unwrap();
        logs.publish().unwrap();
        assert_eq!(logs.path(), copy);
        assert_eq!(fs::read_to_string(&copy).unwrap(), "output\noutput\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Not even if the file it is a link to has just what the log has so far.
    #[test]
    fn the_copy_of_the_log_is_never_another_file() {
        let name = format!("upt-step-twin-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Acme-1.0")).unwrap();
        let copy = dir.join("Acme-1.0/install.log");
        let twin = dir.join("twin");

        // From the archive, empty like a new log.
        fs::write(&twin, "").unwrap();
        fs::hard_link(&twin, &copy).unwrap();
        let logs = Logs::create(
            "Acme-1.0",
            "Acme-1.0",
            &dir,
            &dir.join("run.log"),
            Some(&dir.join("Acme-1.0")),
            Mode::new(false, false),
        )
        .unwrap();
        let mut expected = String::new();
        for step in ["one\n", "two\n"] {
            let before = expected.clone();
            let paths = [&logs.own, &logs.run];
            let mut tee = Tee::new(paths, logs.publish(), false).unwrap();
            tee.write(step.as_bytes());
            tee.finish().unwrap();
            expected += step;
            assert_eq!(fs::read_to_string(&twin).unwrap(), before);
            assert_eq!(fs::read_to_string(&copy).unwrap(), expected);
            logs.publish();

            // From the build, the same as the log after this step.
            fs::write(&twin, &expected).unwrap();
            fs::remove_file(&copy).unwrap();
            fs::hard_link(&twin, &copy).unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Whatever is at the copy's path, only that is replaced.
    #[test]
    fn the_copy_of_the_log_is_made_complete() {
        let name = format!("upt-step-log-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        let build = dir.join("Acme-1.0");
        fs::create_dir_all(&build).unwrap();
        let copy = build.join("install.log");
        let other = dir.join("precious");
        fs::write(&other, "precious").unwrap();
        // As if from the archive.
        std::os::unix::fs::symlink(&other, &copy).unwrap();
        let logs = Logs::create(
            "Acme-1.0",
            "Acme-1.0",
            &dir,
            &dir.join("run.log"),
            Some(&dir.join("Acme-1.0")),
            Mode::new(false, false),
        )
        .unwrap();
        assert_eq!(logs.path(), copy);

        let mut expected = String::new();
        let damages: [&dyn Fn(); 5] = [
            &|| {},
            &|| fs::write(&copy, "short").unwrap(),
            &|| fs::remove_file(&copy).unwrap(),
            &|| {
                fs::remove_file(&copy).unwrap();
                std::os::unix::fs::symlink(&other, &copy).unwrap();
            },
            &|| {
                fs::remove_file(&copy).unwrap();
                fs::hard_link(&other, &copy).unwrap();
            },
        ];
        for damage in damages {
            let paths = [&logs.own, &logs.run];
            let mut tee = Tee::new(paths, logs.publish(), false).unwrap();
            tee.write(b"before\n");
            damage();
            tee.write(b"after\n");
            tee.finish().unwrap();
            logs.publish();
            expected += "before\nafter\n";
            assert!(fs::symlink_metadata(&copy).unwrap().is_file());
            for log in [&copy, &logs.own, &logs.run] {
                assert_eq!(fs::read_to_string(log).unwrap(), expected);
            }
            assert_eq!(fs::read_to_string(&other).unwrap(), "precious");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
