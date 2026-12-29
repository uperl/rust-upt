//! Reports to [CPAN Testers](https://www.cpantesters.org/), and `upt cpantesters`.
//!
//! `upt cpan install` and `upt cpan test` make the reports: see `cpan/report.rs`. Each is
//! [saved](save) as a file first, whether or not it is sent right away, so that what is
//! sent is always what is in the file. Only who it is from is added then.
//!
//! The API is <https://api.cpantesters.org/docs/?url=/v3>. It takes an email address, but
//! no password or token, and it does not notice when it gets the same report twice. So a
//! [`Receipt`] next to the file has what became of it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::CpanTesters;

pub mod grade;
pub mod privacy;

pub use grade::Grade;

/// What the names of the files that `upt cpan` writes end in.
pub const EXTENSION: &str = ".report.json";

/// The `format` of a saved report.
const FORMAT: &str = "upt-cpantesters-report";
/// The `version` of that.
const VERSION: u32 = 1;

/// A report as it is saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    format: String,
    version: u32,
    pub release: Release,
    pub report: Report,
}

/// The release on CPAN that a report is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub distribution: String,
    pub version: String,
    /// The PAUSE ID of who released it.
    pub author: String,
    /// The name of the file.
    pub archive: String,
}

/// What is sent, without the `reporter`: a `NewReport` of the API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// When it was made, and not when it is sent.
    pub created: String,
    pub environment: Environment,
    pub distribution: Distribution,
    pub result: TestResult,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub user_agent: String,
    pub language: Language,
    pub toolchain: BTreeMap<String, String>,
    pub system: System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Language {
    pub name: String,
    pub version: String,
    pub archname: String,
    /// The output of `perl -V`.
    pub build: String,
    pub variables: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct System {
    pub osname: String,
    pub osversion: String,
    /// Environment variables.
    pub variables: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Distribution {
    pub name: String,
    pub version: String,
    pub prerequisites: Vec<Prerequisite>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prerequisite {
    /// Such as `requires` or `test_requires`.
    pub phase: String,
    pub name: String,
    pub need: String,
    /// The version that is there, if it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub have: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestResult {
    pub grade: Grade,
    /// How many seconds the tests took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    /// How many tests there were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<u64>,
    /// What the steps wrote, by their name.
    pub output: Output,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
}

/// What became of a report that was sent, next to its file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    status: Status,
    /// What CPAN Testers calls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    time: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    /// CPAN Testers has it.
    Submitted,
    /// It was sent, but there was no answer.
    Unconfirmed,
}

/// What [`submit`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    /// It is there now, by this ID if it has one.
    Now(Option<String>),
    /// It was sent before.
    Before(Option<String>),
}

/// Where `rust-cpan-overlay` puts what is not from CPAN, or was changed since, in a mirror.
/// Nobody has this as their PAUSE ID.
const NOT_FROM_CPAN: &str = "LOCAL";

impl Release {
    /// The one that is at `url`, if that is that of a release on CPAN, or a mirror of it.
    /// The error is why it is not.
    pub fn from_url(url: &str) -> Result<Self, &'static str> {
        static PATH: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?x) /authors/id/ [A-Z]/ [A-Z][A-Z0-9-]/ (?<author>[A-Z][A-Z0-9-]+)/ (?:[^?\#]*/)?
                (?<archive> (?<dist>[A-Za-z0-9_.+-]*[A-Za-z][A-Za-z0-9_.+-]*?)
                    - (?<version>v?[0-9][A-Za-z0-9_.+]*(?:-TRIAL[0-9]*)?)
                    \.(?:tar\.(?:gz|bz2|xz)|tgz|tbz2?|txz|zip) ) (?:[?\#].*)? $",
            )
            .unwrap()
        });
        let url = url.replace("%2B", "+");
        let found = PATH
            .captures(&url)
            .ok_or("it is not from where a release on CPAN would be")?;
        if &found["author"] == NOT_FROM_CPAN {
            return Err("it was added to the mirror as LOCAL, and is not from CPAN");
        }
        Ok(Self {
            distribution: found["dist"].to_string(),
            version: found["version"].to_string(),
            author: found["author"].to_string(),
            archive: found["archive"].to_string(),
        })
    }
}

impl Saved {
    pub fn new(release: Release, report: Report) -> Self {
        Self {
            format: FORMAT.to_string(),
            version: VERSION,
            release,
            report,
        }
    }

    /// Read the one in `file`, and check it.
    fn load(file: &mut File) -> Result<Self> {
        let mut text = String::new();
        file.read_to_string(&mut text).context("reading it")?;
        let value: Value = serde_json::from_str(&text).context("it is not valid JSON")?;
        ensure!(
            value.get("format").and_then(Value::as_str) == Some(FORMAT),
            "it is not a report that upt saved"
        );
        let version = value.get("version").and_then(Value::as_u64);
        ensure!(
            version == Some(u64::from(VERSION)),
            "its format has version {}, and this upt only supports {VERSION}",
            version.map_or("(none)".to_string(), |version| version.to_string())
        );
        let saved: Self = serde_json::from_value(value).context("it is not a valid report")?;
        saved.check().context("it is not a valid report")?;
        Ok(saved)
    }

    /// Check what the API would, and that it all belongs together.
    fn check(&self) -> Result<()> {
        static PERL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^5\.[0-9]+\.[0-9]+").unwrap());
        static CREATED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$").unwrap()
        });
        let Report {
            created,
            environment,
            distribution,
            result,
        } = &self.report;
        let release = &self.release;
        for (name, value) in [
            ("release.distribution", &release.distribution),
            ("release.version", &release.version),
            ("release.author", &release.author),
            ("release.archive", &release.archive),
            ("language.archname", &environment.language.archname),
            ("system.osname", &environment.system.osname),
        ] {
            ensure!(!value.trim().is_empty(), "{name} is empty");
        }
        ensure!(
            distribution.name == release.distribution && distribution.version == release.version,
            "the distribution is not that of the release"
        );
        ensure!(
            release.author != NOT_FROM_CPAN,
            "the release is not from CPAN, but {NOT_FROM_CPAN}"
        );
        ensure!(CREATED.is_match(created), "`created` is not a time");
        let language = &environment.language;
        ensure!(
            language.name == "Perl 5" && PERL.is_match(&language.version),
            "`{} {}` is not a version of Perl 5",
            language.name,
            language.version
        );
        let Output {
            configure,
            build,
            test,
        } = &result.output;
        ensure!(
            configure.is_some() || build.is_some() || test.is_some(),
            "there is no output"
        );
        ensure!(
            test.is_some() || !matches!(result.grade, Grade::Pass | Grade::Fail),
            "there is no output of tests, but the grade is {}",
            result.grade
        );
        ensure!(
            result.duration.is_none_or(|seconds| seconds >= 0.0),
            "the duration is negative"
        );
        Ok(())
    }

    /// What to send for this.
    fn payload(&self, reporter: &Reporter) -> Result<Value> {
        let mut payload = json!({ "reporter": { "email": reporter.email } });
        if let Some(name) = &reporter.name {
            payload["reporter"]["name"] = json!(name);
        }
        let Value::Object(report) = serde_json::to_value(&self.report)? else {
            unreachable!("a struct is an object");
        };
        payload.as_object_mut().unwrap().extend(report);
        Ok(payload)
    }
}

/// Who reports are from, and where they go.
#[derive(Debug)]
pub struct Reporter {
    name: Option<String>,
    email: String,
    url: String,
    http: reqwest::Client,
}

impl Reporter {
    pub fn new(config: &CpanTesters) -> Result<Self> {
        let set = |value: &Option<String>| {
            let value = value.as_deref().map(str::trim);
            value.filter(|v| !v.is_empty()).map(str::to_string)
        };
        let email = set(&config.email)
            .context("`email` is not set in the [cpantesters] section of the config")?;
        ensure!(
            email.split_once('@').is_some_and(|(user, host)| {
                !user.is_empty() && !host.is_empty() && !email.contains(char::is_whitespace)
            }),
            "`email` in the [cpantesters] section of the config is not an email address"
        );
        let http = reqwest::Client::builder()
            .user_agent(crate::cpan::USER_AGENT)
            // The documentation has one that means something else.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            name: set(&config.name),
            email,
            url: format!("{}/v3/report", config.api_base_url.trim_end_matches('/')),
            http,
        })
    }

    /// Send the `payload`. The error says whether it may have arrived anyway.
    async fn send(&self, payload: &Value) -> Result<Option<String>, SendError> {
        let failed = |err: reqwest::Error| SendError {
            may_have_arrived: !(err.is_connect() || err.is_builder()),
            // Without the URL, which can have a password.
            error: anyhow::Error::new(err.without_url()).context("sending it to CPAN Testers"),
        };
        let request = self
            .http
            .post(&self.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload.to_string());
        let response = request.send().await.map_err(failed)?;
        let status = response.status();
        let body = response.bytes().await;
        // This is what is documented for a duplicate.
        if status.is_success() || status == reqwest::StatusCode::SEE_OTHER {
            // It is there, even if this cannot tell what it is called.
            let answer = body.ok().and_then(|b| serde_json::from_slice(&b).ok());
            let answer: Value = answer.unwrap_or_default();
            return Ok(answer["id"].as_str().map(printable));
        }
        Err(SendError {
            // A gateway says this, too, when it does not know.
            may_have_arrived: status.is_server_error(),
            error: anyhow::anyhow!(
                "CPAN Testers answered HTTP {}{}",
                status.as_u16(),
                describe(&body.unwrap_or_default())
            ),
        })
    }
}

struct SendError {
    may_have_arrived: bool,
    error: anyhow::Error,
}

/// The messages in the `body` of an answer that is an error, to add to a message.
fn describe(body: &[u8]) -> String {
    let answer: Value = serde_json::from_slice(body).unwrap_or_default();
    let errors = answer["errors"].as_array().into_iter().flatten();
    let errors: Vec<String> = errors
        .filter_map(|error| {
            let message = printable(error["message"].as_str()?);
            Some(match error["path"].as_str() {
                Some(path) => format!("{message} ({})", printable(path)),
                None => message,
            })
        })
        .take(5)
        .collect();
    if errors.is_empty() {
        String::new()
    } else {
        format!(": {}", errors.join(", "))
    }
}

/// `text` from elsewhere as it can be shown on a terminal.
fn printable(text: &str) -> String {
    let text = text.chars().filter(|c| !c.is_control());
    text.take(200).collect()
}

/// Write `value` to a new file at `path`, or not at all.
fn write_new(path: &Path, value: &impl Serialize) -> Result<()> {
    let text = crate::json::to_string(&serde_json::to_value(value)?, false);
    let what = || format!("writing {}", path.display());
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // It is for review before it is for everyone.
        options.mode(0o600);
    }
    let mut file = options.open(path).with_context(what)?;
    if let Err(err) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = fs::remove_file(path);
        return Err(err).with_context(what);
    }
    Ok(())
}

/// Save a report as a new file at `path`.
pub fn save(path: &Path, saved: &Saved) -> Result<()> {
    write_new(path, saved)
}

/// Where the [`Receipt`] for the report at `path` is.
fn receipt_path(path: &Path) -> PathBuf {
    path.with_extension("submission.json")
}

/// The receipt at `path`, if there is one.
fn read_receipt(path: &Path) -> Result<Option<Receipt>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let receipt = serde_json::from_slice(&text).with_context(|| {
        format!(
            "{} does not tell whether it was submitted before",
            path.display()
        )
    })?;
    Ok(Some(receipt))
}

/// Put a receipt at `path`, in place of the one that is there.
fn write_receipt(path: &Path, status: Status, id: Option<String>) -> Result<()> {
    let receipt = Receipt {
        status,
        id,
        time: crate::cpan::iso_timestamp(),
    };
    let new = path.with_extension(format!("json.{}", std::process::id()));
    write_new(&new, &receipt)?;
    fs::rename(&new, path).with_context(|| format!("writing {}", path.display()))
}

/// Open the report at `path`, and lock it for as long as the file is open. Another process
/// that submits it has to be done before that.
fn open_locked(path: &Path) -> Result<File> {
    let file = File::open(path).context("opening it")?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(TryLockError::WouldBlock) => {}
        Err(TryLockError::Error(err)) => return Err(err).context("locking it"),
    }
    eprintln!(
        "{}: waiting for another process that submits it",
        path.display()
    );
    file.lock().context("locking it")?;
    Ok(file)
}

/// Send the report in the file at `path`, unless that was done before. The file is left
/// as it is.
pub async fn submit(reporter: &Reporter, path: &Path) -> Result<Submitted> {
    // The one for the file itself, whatever leads to it.
    let real = fs::canonicalize(path).context("finding it")?;
    // From before it looks for the receipt until that says what became of it, so that only
    // one process at a time does this.
    let mut file = open_locked(&real)?;
    let saved = Saved::load(&mut file)?;
    let receipt = receipt_path(&real);
    let before = read_receipt(&receipt)?;
    if let Some(Receipt {
        status: Status::Submitted,
        id,
        ..
    }) = before
    {
        return Ok(Submitted::Before(id));
    }
    if before.is_some() {
        eprintln!(
            "warning: {}: it was sent before, without an answer, and may be there twice now",
            path.display()
        );
    }
    let payload = saved.payload(reporter)?;
    // Before it is sent, so that nothing that happens then can lead to a second one
    // without a warning.
    write_receipt(&receipt, Status::Unconfirmed, None)?;
    let result = match reporter.send(&payload).await {
        Ok(id) => {
            write_receipt(&receipt, Status::Submitted, id.clone())
                .context("it was submitted, but that could not be recorded")?;
            Ok(Submitted::Now(id))
        }
        Err(SendError {
            may_have_arrived: true,
            error,
        }) => Err(error.context("it may have arrived or not")),
        Err(SendError { error, .. }) => {
            if before.is_none() {
                let _ = fs::remove_file(&receipt);
            }
            Err(error)
        }
    };
    // This ends the lock.
    drop(file);
    result
}

/// The `cpantesters` command line as a clap [`clap::Command`], for `upt completions`.
pub fn command() -> clap::Command {
    <Cli as clap::CommandFactory>::command().name("cpantesters")
}

/// Send saved test reports to CPAN Testers.
#[derive(Debug, Parser)]
#[command(
    name = "upt cpantesters",
    version,
    about = "Send saved test reports to CPAN Testers",
    long_about = None,
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Send reports that `upt cpan install` or `upt cpan test` saved, with
    /// `--save-report` or because `--report` could not send them. They are public from
    /// then on, along with the name and email address in the config.
    ///
    /// One that was submitted before is skipped. The exit status is 1 if any of them
    /// could not be submitted, and the others still are.
    Submit(SubmitArgs),
}

#[derive(Debug, Args)]
struct SubmitArgs {
    /// Files with a report, or run directories, for all reports in them.
    #[arg(value_name = "REPORT", required = true)]
    paths: Vec<PathBuf>,
}

/// Entry point for the `cpantesters` built-in.
pub fn run(cx: &crate::Cx, args: &[String]) -> Result<i32> {
    let argv =
        std::iter::once(OsString::from("upt cpantesters")).chain(args.iter().map(OsString::from));
    let Cli {
        command: Command::Submit(args),
    } = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            err.print().ok();
            return Ok(err.exit_code());
        }
    };
    let reporter = Reporter::new(&cx.cpantesters)?;
    let mut failed = 0;
    let mut files = Vec::new();
    for path in args.paths {
        match reports_in(&path) {
            Ok(found) => files.extend(found),
            Err(err) => {
                failed += 1;
                eprintln!("{}: {err:#}", path.display());
            }
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    let count = files.len() + failed;
    for path in files {
        let named = |id: Option<String>| id.map_or(String::new(), |id| format!(" ({id})"));
        match runtime.block_on(submit(&reporter, &path)) {
            Ok(Submitted::Now(id)) => println!("{}: submitted{}", path.display(), named(id)),
            Ok(Submitted::Before(id)) => {
                println!(
                    "{}: skipped, was submitted before{}",
                    path.display(),
                    named(id)
                );
            }
            Err(err) => {
                failed += 1;
                eprintln!("{}: not submitted: {err:#}", path.display());
            }
        }
    }
    if failed == 0 {
        return Ok(0);
    }
    bail!("{failed} of {count} could not be submitted")
}

/// The files with reports that `path` stands for: itself, or those in that directory.
fn reports_in(path: &Path) -> Result<Vec<PathBuf>> {
    if !fs::metadata(path)?.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(path)? {
        let name = entry?.file_name();
        if name.to_string_lossy().ends_with(EXTENSION) {
            found.push(path.join(name));
        }
    }
    ensure!(!found.is_empty(), "there are no reports in there");
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_what_its_archive_is_called() {
        let at = |path: &str| {
            Release::from_url(&format!("https://cpan.example/authors/id/{path}"))
                .ok()
                .map(|r| (r.distribution, r.version, r.author))
        };
        let is = |d: &str, v: &str, a: &str| Some((d.to_string(), v.to_string(), a.to_string()));
        for (path, expected) in [
            (
                "P/PL/PLICEASE/FFI-Platypus-2.10.tar.gz",
                is("FFI-Platypus", "2.10", "PLICEASE"),
            ),
            (
                "E/ET/ETHER/Moose-2.2207-TRIAL.tar.gz",
                is("Moose", "2.2207-TRIAL", "ETHER"),
            ),
            (
                "A/AB/ABC/sub/dir/Foo-v1.2.3.zip",
                is("Foo", "v1.2.3", "ABC"),
            ),
            ("A/AB/ABC/Foo-1.0_01.tgz", is("Foo", "1.0_01", "ABC")),
            (
                "A/AB/ABC/Foo-2-Bar-1.0%2Bx.tar.gz",
                is("Foo-2-Bar", "1.0+x", "ABC"),
            ),
            ("A/AB/ABC/Foo.tar.gz", None),
            ("A/AB/ABC/Foo-1.0.pm", None),
            ("Foo-1.0.tar.gz", None),
            ("L/LO/LOCAL/Foo-1.0.tar.gz", None),
            ("L/LO/LOCAL/sub/Foo-1.0.tar.gz", None),
            ("L/LO/LOCALE/Foo-1.0.tar.gz", is("Foo", "1.0", "LOCALE")),
        ] {
            assert_eq!(at(path), expected, "{path}");
        }
        assert!(Release::from_url("https://example.com/Foo-1.0.tar.gz").is_err());
        assert!(Release::from_url("").is_err());
    }

    #[test]
    fn a_receipt_is_next_to_its_report() {
        for (path, receipt) in [
            ("/x/A-1.0.report.json", "/x/A-1.0.report.submission.json"),
            ("/x/mine", "/x/mine.submission.json"),
        ] {
            assert_eq!(receipt_path(Path::new(path)), Path::new(receipt));
            assert!(!receipt.ends_with(EXTENSION));
        }
    }

    #[test]
    fn a_reporter_takes_an_email_address() {
        let config = |email: &str| CpanTesters {
            email: Some(email.to_string()),
            name: Some(" ".to_string()),
            ..CpanTesters::default()
        };
        let reporter = Reporter::new(&config(" me@example.com ")).unwrap();
        assert_eq!(reporter.email, "me@example.com");
        assert_eq!(reporter.name, None);
        assert_eq!(reporter.url, "https://api.cpantesters.org/v3/report");
        for email in ["", " ", "me", "@example.com", "me@", "a b@example.com"] {
            assert!(Reporter::new(&config(email)).is_err(), "{email:?}");
        }
        assert!(Reporter::new(&CpanTesters::default()).is_err());
    }
}
