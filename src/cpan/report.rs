//! Making reports for CPAN Testers out of what the steps of a build did.
//!
//! This is only for releases from CPAN, and only for those that were to be tested. What it
//! takes comes from `upt` itself and the perl, which needs no more modules for it than it
//! comes with. Nothing here makes a difference to how the build goes on: what goes wrong is
//! a warning.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result, ensure};
use cpan_distribution_build::{BuildTool, Dependency, Distribution};
use regex::Regex;

use super::{Installer, Resolved, step};
use crate::config::{CpanTesters, ReportMode};
use crate::cpantesters::grade::{Step, Verdict, verdict};
use crate::cpantesters::privacy::{Filter, is_wanted};
use crate::cpantesters::{
    self, Environment, Grade, Language, Output, Prerequisite, Release, Report, Reporter, Saved,
    Submitted, System, TestResult,
};

/// How much of the output of a step is in a report, in bytes.
const MAX_OUTPUT: usize = 1_000_000;

/// The modules whose versions are in every report, as with `CPAN::Reporter`.
const TOOLCHAIN: [&str; 21] = [
    "CPAN",
    "CPAN::Meta",
    "Cwd",
    "ExtUtils::CBuilder",
    "ExtUtils::Command",
    "ExtUtils::Install",
    "ExtUtils::MakeMaker",
    "ExtUtils::Manifest",
    "ExtUtils::ParseXS",
    "File::Spec",
    "JSON",
    "JSON::PP",
    "Module::Build",
    "Module::Signature",
    "Parse::CPAN::Meta",
    "Test2",
    "Test::Harness",
    "Test::More",
    "YAML",
    "YAML::Syck",
    "version",
];

/// Reporting in one run, if it is enabled.
pub(super) struct Reports {
    /// To send them with. They are only saved without it.
    reporter: Option<Reporter>,
    /// The releases that there is a report about, by their label, and its grade. One can be
    /// tested twice, to be installed and for its own sake.
    done: Mutex<HashSet<(String, Grade)>>,
}

/// The build of a release that there is to be a report about, as far as it is.
pub(super) struct Testing {
    release: Release,
    output: Output,
}

/// What a perl says about itself.
struct PerlInfo {
    version: String,
    archname: String,
    osname: String,
    osvers: String,
    executable: String,
    ids: String,
    /// The output of `perl -V`.
    summary: String,
}

impl Reports {
    pub fn new(mode: ReportMode, config: &CpanTesters) -> Option<Self> {
        let reporter = match mode {
            ReportMode::Off => return None,
            ReportMode::Save => None,
            ReportMode::Submit => Reporter::new(config)
                .inspect_err(|err| {
                    eprintln!("warning: reports are only saved, and not submitted: {err:#}");
                })
                .ok(),
        };
        Some(Self {
            reporter,
            done: Mutex::new(HashSet::new()),
        })
    }
}

impl Installer {
    /// Begin with a report about `release`, which is going to be tested, if there is to be
    /// one.
    pub(super) fn begin_report(&self, release: Option<&Resolved>) -> Option<Testing> {
        self.reports.as_ref()?;
        let resolved = release?;
        let release = Release::from_url(&resolved.url)
            .inspect_err(|why| {
                eprintln!("warning: no report about {}: {why}", resolved.label());
            })
            .ok()?;
        Some(Testing {
            release,
            output: Output::default(),
        })
    }

    /// Take note of how a `step` went, and make the report if that is all it takes.
    /// `testing` is `None` from then on. With a static install, `is_native`.
    pub(super) async fn report_step(
        &self,
        testing: &mut Option<Testing>,
        dist: &Distribution,
        logs: &step::Logs,
        is_native: bool,
        step: &str,
        outcome: &step::Outcome,
    ) {
        let Some(current) = testing else { return };
        let output = Some(outcome.output.clone());
        match step {
            "configure" => current.output.configure = output,
            "build" => current.output.build = output,
            "test" => current.output.test = output,
            _ => return,
        }
        // This takes a while, and there is nothing to be made of it.
        if step != "test" && outcome.status.success() && (is_native || is_configured(dist)) {
            return;
        }
        let result = perl_info(dist, logs).map(|info| {
            let (needs_other_perl, is_incomplete) = unsatisfied(dist, &info, is_native, step);
            let verdict = verdict(&Step {
                step,
                output: &outcome.output,
                success: outcome.status.success(),
                interrupted: is_interrupted(outcome),
                is_configured: is_native || is_configured(dist),
                needs_other_perl,
                is_incomplete,
                only_status: !is_native && has_several_tests(dist),
            });
            (info, verdict)
        });
        match result {
            Ok((_, Verdict::Continue)) => {}
            Ok((_, Verdict::Discard(why))) => {
                *testing = None;
                println!("{}  report  skipped ({why})", logs.label);
            }
            Ok((info, Verdict::Report(grade))) => {
                let testing = testing.take().expect("this is still to be reported");
                let seconds = (step == "test").then_some(outcome.seconds);
                self.finish_report(testing, dist, logs, &info, grade, seconds)
                    .await;
            }
            Err(err) => {
                *testing = None;
                eprintln!("warning: no report about {}: {err:#}", logs.label);
            }
        }
    }

    /// Make the report about a release that is not even configured, because it needs
    /// another perl, as `why` says.
    pub(super) async fn report_wrong_perl(
        &self,
        testing: &mut Option<Testing>,
        dist: &Distribution,
        logs: &step::Logs,
        why: &str,
    ) {
        let Some(mut testing) = testing.take() else {
            return;
        };
        testing.output.configure = Some(format!("{why}\n"));
        match perl_info(dist, logs) {
            Ok(info) => {
                self.finish_report(testing, dist, logs, &info, Grade::Na, None)
                    .await;
            }
            Err(err) => eprintln!("warning: no report about {}: {err:#}", logs.label),
        }
    }

    async fn finish_report(
        &self,
        testing: Testing,
        dist: &Distribution,
        logs: &step::Logs,
        info: &PerlInfo,
        grade: Grade,
        seconds: Option<f64>,
    ) {
        let Some(reports) = &self.reports else { return };
        let label = &logs.label;
        let key = (label.clone(), grade);
        if !reports.done.lock().unwrap().insert(key) {
            println!("{label}  report  {grade} skipped (reported before)");
            return;
        }
        let path = self
            .run_dir
            .join(format!("{}{}", logs.name, cpantesters::EXTENSION));
        let saved = make(testing, dist, logs, info, grade, seconds)
            .and_then(|saved| cpantesters::save(&path, &saved));
        if let Err(err) = saved {
            eprintln!("warning: could not save the report about {label}: {err:#}");
            return;
        }
        let Some(reporter) = &reports.reporter else {
            println!("{label}  report  {grade} saved in {}", path.display());
            return;
        };
        match cpantesters::submit(reporter, &path).await {
            Ok(Submitted::Now(id) | Submitted::Before(id)) => {
                let id = id.map_or(String::new(), |id| format!(" ({id})"));
                println!("{label}  report  {grade} submitted{id}");
            }
            Err(err) => {
                println!("{label}  report  {grade} saved in {}", path.display());
                eprintln!(
                    "warning: the report about {label} was not submitted: {err:#}; to try that \
                     again, use `upt cpantesters submit`"
                );
            }
        }
    }
}

/// Put together the report, without what is not for everyone.
fn make(
    testing: Testing,
    dist: &Distribution,
    logs: &step::Logs,
    info: &PerlInfo,
    grade: Grade,
    seconds: Option<f64>,
) -> Result<Saved> {
    static TESTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^Files=\d+, Tests=(\d+),").unwrap());
    let environment = environment(dist, logs)?;
    let filter = Filter::new(&environment);
    let Testing { release, output } = testing;
    let tests = output.test.as_deref().and_then(|output| {
        let found = TESTS.captures_iter(output).last()?;
        found[1].parse().ok()
    });
    let clean = |output: Option<String>| output.map(|text| shorten(&filter.text(&text)));
    let output = Output {
        configure: clean(output.configure),
        build: clean(output.build),
        test: clean(output.test),
    };
    let version_of = |module: &str| {
        let found = dist.perl.module(module)?;
        Some(found.version.unwrap_or_else(|| "unknown".to_string()))
    };
    let tree = dist.dependencies();
    let mut prerequisites = Vec::new();
    for (phase, deps) in [
        ("configure_requires", &tree.configure),
        ("build_requires", &tree.build),
        ("requires", &tree.runtime),
        ("test_requires", &tree.test),
    ] {
        for dep in &deps.requires {
            prerequisites.push(Prerequisite {
                phase: phase.to_string(),
                name: dep.module.clone(),
                need: match dep.version.trim() {
                    "" => "0".to_string(),
                    version => version.to_string(),
                },
                have: match dep.module.as_str() {
                    "perl" => Some(info.version.clone()),
                    module => version_of(module),
                },
            });
        }
    }
    let variables = [("$^X", &info.executable), ("$UID/$EUID", &info.ids)];
    let report = Report {
        created: super::iso_timestamp(),
        environment: Environment {
            user_agent: super::USER_AGENT.replace('/', " "),
            language: Language {
                name: "Perl 5".to_string(),
                version: info.version.clone(),
                archname: info.archname.clone(),
                build: filter.text(&info.summary),
                variables: variables
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), filter.text(value)))
                    .collect(),
            },
            toolchain: TOOLCHAIN
                .into_iter()
                .filter_map(|module| Some((module.to_string(), version_of(module)?)))
                .collect(),
            system: System {
                osname: info.osname.clone(),
                osversion: info.osvers.clone(),
                variables: filter.environment(&environment),
            },
        },
        distribution: cpantesters::Distribution {
            name: release.distribution.clone(),
            version: release.version.clone(),
            prerequisites,
        },
        result: TestResult {
            grade,
            duration: seconds.map(|seconds| (seconds * 100.0).round() / 100.0),
            tests,
            output,
        },
    };
    Ok(Saved::new(release, report))
}

/// The environment that the steps of `dist` run with.
fn environment(dist: &Distribution, logs: &step::Logs) -> Result<BTreeMap<String, String>> {
    let mut command = dist.perl.perl_command();
    logs.prepare_environment(&mut command)?;
    let text = |s: &std::ffi::OsStr| s.to_string_lossy().into_owned();
    let mut all: BTreeMap<String, String> = std::env::vars_os()
        .map(|(name, value)| (text(&name), text(&value)))
        .collect();
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => all.insert(text(name), text(value)),
            None => all.remove(&text(name)),
        };
    }
    Ok(all)
}

/// Ask the perl that `dist` is built with about itself, with what it always has.
fn perl_info(dist: &Distribution, logs: &step::Logs) -> Result<PerlInfo> {
    const ASK: &str = r#"print join "\n", sprintf("%vd", $^V),
        (map { defined $Config::Config{$_} ? $Config::Config{$_} : "" } qw(archname osname osvers)),
        $^X, join(" / ", $<, $>), """#;
    let ask = |args: &[&str]| -> Result<String> {
        let mut command = dist.perl.perl_command();
        logs.prepare_environment(&mut command)?;
        // It shows all that are called that.
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.to_uppercase().starts_with("PERL") && !is_wanted(&text) {
                command.env_remove(name);
            }
        }
        let out = command
            .args(args)
            .stdin(Stdio::null())
            .output()
            .context("running perl")?;
        ensure!(out.status.success(), "perl does not tell what it is");
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let about = ask(&["-MConfig", "-e", ASK])?;
    let mut lines = about.lines().map(str::to_string);
    let mut next = || lines.next().context("perl does not tell what it is");
    Ok(PerlInfo {
        version: next()?,
        archname: next()?,
        osname: next()?,
        osvers: next()?,
        executable: next()?,
        ids: next()?,
        summary: ask(&["-V"])?,
    })
}

/// Whether what `dist` needs to get through `step` has another version of perl, and
/// whether it has a module that is not there.
fn unsatisfied(dist: &Distribution, info: &PerlInfo, is_native: bool, step: &str) -> (bool, bool) {
    let tree = dist.dependencies();
    let all = [
        (&tree.configure, !is_native),
        (&tree.build, step != "configure"),
        (&tree.runtime, step != "configure"),
        (&tree.test, step == "test"),
    ];
    let every = [&tree.configure, &tree.build, &tree.runtime, &tree.test];
    let needs_other = |dep: &&Dependency| {
        dep.module == "perl" && !crate::dist::version_satisfies(&dep.version, &info.version)
    };
    let needs_other_perl =
        (every.into_iter().flat_map(|phase| &phase.requires)).any(|dep| needs_other(&dep));
    let is_incomplete = all
        .into_iter()
        .filter(|(_, is_needed)| *is_needed)
        .flat_map(|(phase, _)| &phase.requires)
        .any(|dep| !super::satisfied(&dist.perl, dep));
    (needs_other_perl, is_incomplete)
}

/// Whether configuring `dist` left what it is built with.
fn is_configured(dist: &Distribution) -> bool {
    let script = match dist.build_tool {
        BuildTool::Eumm => "Makefile",
        BuildTool::ModuleBuild => "Build",
    };
    dist.root.join(script).is_file()
}

/// Whether `make test` can run several sets of tests, or one without a test harness.
fn has_several_tests(dist: &Distribution) -> bool {
    fn has_another(dir: &Path, is_top: bool) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => name != "t" && has_another(&entry.path(), false),
                _ => !is_top && name == "Makefile.PL",
            }
        })
    }
    dist.build_tool == BuildTool::Eumm
        && (dist.root.join("test.pl").is_file() || has_another(&dist.root, true))
}

/// Whether the step was ended by a signal.
fn is_interrupted(outcome: &step::Outcome) -> bool {
    // Elsewhere, that is a status like any other.
    !outcome.status.success() && outcome.status.code().is_none()
}

/// `text` without its middle, if it is too long for a report.
fn shorten(text: &str) -> String {
    if text.len() <= MAX_OUTPUT {
        return text.to_string();
    }
    let mut head = MAX_OUTPUT / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - MAX_OUTPUT / 2;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n\n[upt left out {} bytes here]\n\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_output_loses_its_middle() {
        assert_eq!(shorten("short"), "short");
        let text = format!("start{}end", "\u{e9}".repeat(MAX_OUTPUT));
        let short = shorten(&text);
        assert!(short.starts_with("start") && short.ends_with("end"));
        assert!(short.len() < MAX_OUTPUT + 100);
        assert!(short.contains("[upt left out "));
    }
}
