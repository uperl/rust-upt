//! `upt minicpan` — create and update a minimal local CPAN mirror.
//!
//! The mirror has the upstream's `modules/02packages.details.txt.gz` and, under
//! `authors/id/`, the archives which that refers to. That is all `upt cpan` and
//! `cpanm --mirror-only` need to install from it.
//!
//! # Updating
//!
//! What is in the mirror always goes with its index:
//!
//! 1. the new index is downloaded, but not yet put in place;
//! 2. the archives it refers to are downloaded, except for those there already;
//! 3. only if that got all of them, the new index replaces the old one;
//! 4. only then, archives which it does not refer to are removed.
//!
//! # State
//!
//! `.upt-minicpan/` in the mirror is where files are until they are complete, and
//! has the list of archives that belong to the mirror ([`State`]). Nothing else is
//! ever removed, unless `--prune-untracked` asks for that. An archive is added to the
//! list before it is downloaded and leaves it after it is removed, so that one is not
//! forgotten if a run does not get to its end.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser};
use cpan_distribution_extractor::Format;
use cpan_packagedetails::PackageDetails;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use crate::config::DEFAULT_MIRROR_BASE_URL;
use crate::cpan::{fetch, file_url_path, http_client_builder};

/// The index, relative to a mirror's base.
const INDEX: &str = "modules/02packages.details.txt.gz";

/// Where the archives are, relative to a mirror's base.
const ARCHIVES: &str = "authors/id";

/// The directories, in a mirror's base, that `--prune-untracked` is about.
const PRUNE_UNTRACKED: [&str; 2] = ["authors", "modules"];

/// Where `upt` keeps what is not part of the mirror proper.
const STATE_DIR: &str = ".upt-minicpan";

/// How many archives to handle at a time.
const JOBS: usize = 8;

/// How often to try a download, as a few of tens of thousands can fail.
const ATTEMPTS: u32 = 3;

/// After this many archives could not be had, do not try the rest.
const MAX_FAILURES: usize = 10;

/// How long an upstream can go without sending anything.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The time between progress messages.
const PROGRESS: Duration = Duration::from_secs(5);

/// The `minicpan` command line as a clap [`clap::Command`], for
/// `upt completions`.
pub fn command() -> clap::Command {
    <Cli as clap::CommandFactory>::command().name("minicpan")
}

/// Create or update a minimal local CPAN mirror.
#[derive(Debug, Parser)]
#[command(
    name = "upt minicpan",
    version,
    about = "Create or update a minimal local CPAN mirror",
    long_about = "Create or update a minimal local CPAN mirror: the package index, and only the \
                  archives it refers to. Archives that are there already are not downloaded again, \
                  and those of the mirror that a new index no longer refers to are removed."
)]
struct Cli {
    /// Where the mirror is, or is to be created. The default is `minicpan` in the
    /// home directory.
    #[arg(long, value_name = "PATH")]
    directory: Option<PathBuf>,

    /// The CPAN mirror to copy from, overriding `cpan.mirror-base-url`: a URL, or
    /// the path of a local mirror.
    #[arg(long, value_name = "URL")]
    mirror_base_url: Option<String>,

    #[command(flatten)]
    pruning: Pruning,
}

/// What to remove from the mirror, and whether to do anything else.
#[derive(Debug, Clone, Copy, Args)]
struct Pruning {
    /// Do not update the mirror, only remove what its present index does not refer
    /// to. This does not need the network.
    #[arg(long = "prune-only", conflicts_with = "mirror_base_url")]
    only: bool,

    /// List what would be removed, and do not remove it. The mirror is still
    /// updated, without --prune-only.
    #[arg(long = "prune-dry-run")]
    dry_run: bool,

    /// Also remove everything else in the mirror's `authors` and `modules`
    /// directories that is not part of the mirror, whatever it is and wherever it
    /// came from. The mirror is still updated, without --prune-only.
    #[arg(long = "prune-untracked")]
    untracked: bool,
}

/// Run `upt minicpan`. `args` excludes the program name.
pub fn run(cx: &crate::Cx, args: &[String]) -> Result<i32> {
    let argv =
        std::iter::once(OsString::from("upt minicpan")).chain(args.iter().map(OsString::from));
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            err.print().ok();
            return Ok(err.exit_code());
        }
    };

    let default = dirs::home_dir().map(|home| home.join("minicpan"));
    let directory = cli
        .directory
        .or_else(|| default.clone())
        .context("could not determine the home directory; use --directory")?;
    let directory = std::path::absolute(&directory)
        .with_context(|| format!("invalid directory {}", directory.display()))?;
    if cli.pruning.untracked {
        check_prune_untracked(&directory)?;
    }
    if cli.pruning.only {
        println!("mirror: {}", directory.display());
        prune_only(&directory, cli.pruning)?;
        return Ok(0);
    }

    let (upstream, replaced) = choose_upstream(
        cli.mirror_base_url.as_deref(),
        &cx.cpan.mirror_base_url,
        &directory,
        default.as_deref(),
    )?;
    if cli.pruning.untracked
        && let Some(path) = file_url_path(&upstream)?
        && let Some(dir) = PRUNE_UNTRACKED
            .iter()
            .find(|dir| resolve(&path).starts_with(resolve(&directory.join(dir))))
    {
        bail!("the upstream is in the mirror's `{dir}`, so --prune-untracked would remove it");
    }
    if replaced {
        eprintln!(
            "note: cpan.mirror-base-url is a local minicpan; updating from {}",
            printable(&upstream)
        );
    }
    println!("mirror: {}", directory.display());
    println!("upstream: {}", printable(&upstream));

    let http = http_client_builder()
        .read_timeout(READ_TIMEOUT)
        .build()
        .context("building the HTTP client")?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?
        .block_on(update(http, &upstream, &directory, cli.pruning))?;
    Ok(0)
}

/// The base URL of the mirror to copy from, without a `/` at its end, and whether
/// that is the built-in default because the `configured` one is no upstream: it is
/// the destination, or the `default` one.
fn choose_upstream(
    explicit: Option<&str>,
    configured: &str,
    destination: &Path,
    default: Option<&Path>,
) -> Result<(String, bool)> {
    let is = |url: &str, dir: &Path| -> Result<bool> {
        Ok(file_url_path(url)?.is_some_and(|path| resolve(&path) == resolve(dir)))
    };
    let (url, replaced) = if let Some(explicit) = explicit {
        let url = base_url(explicit)?;
        if is(&url, destination)? {
            bail!(
                "--mirror-base-url {explicit} is the mirror to update, {}; it cannot be its own upstream",
                destination.display()
            );
        }
        (url, false)
    } else {
        let url = base_url(configured).context("cpan.mirror-base-url")?;
        let mut local = is(&url, destination)?;
        if let Some(default) = default {
            local |= is(&url, default)?;
        }
        if local {
            (DEFAULT_MIRROR_BASE_URL.to_string(), true)
        } else {
            (url, false)
        }
    };
    Ok((url.trim_end_matches('/').to_string(), replaced))
}

/// Fail if `directory` has something for `--prune-untracked` to remove but no mirror yet,
/// as that is then unlikely to be meant.
fn check_prune_untracked(directory: &Path) -> Result<()> {
    if directory.join(INDEX).exists() {
        return Ok(());
    }
    for dir in PRUNE_UNTRACKED {
        if fs::symlink_metadata(directory.join(dir)).is_ok() {
            bail!(
                "{} is not a complete mirror yet, but has `{dir}`, where --prune-untracked would \
                 remove files; update it without --prune-untracked first",
                directory.display()
            );
        }
    }
    Ok(())
}

/// `spec` as a URL, if it is the path of a local mirror.
fn base_url(spec: &str) -> Result<String> {
    if spec.contains("://") || spec.starts_with("file:") {
        return Ok(spec.to_string());
    }
    let path = match (spec.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(spec),
    };
    std::path::absolute(&path)
        .ok()
        .and_then(|path| Url::from_directory_path(path).ok())
        .map(String::from)
        .ok_or_else(|| anyhow!("{spec:?} is neither a URL nor a path"))
}

/// `path` without symbolic links and `..`, as far as it exists.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        return path;
    }
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let mut resolved = resolve(parent);
    match path.components().next_back() {
        Some(Component::Normal(name)) => resolved.push(name),
        Some(Component::ParentDir) => {
            resolved.pop();
        }
        _ => {}
    }
    resolved
}

/// `url` without the user name and password it may have.
fn printable(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_string();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_string();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}

/// What is known of an archive that was complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    size: u64,
    /// The file's modification time, in nanoseconds since the epoch. As long as
    /// that and the size are the same, the file is not read to check it.
    modified: u64,
    sha256: String,
}

/// The archives that belong to the mirror, by their path under `authors/id/`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    /// Nothing is known of an archive that was yet to be downloaded or checked.
    archives: BTreeMap<String, Option<Known>>,
}

impl State {
    const VERSION: u32 = 1;

    fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(State {
                    version: Self::VERSION,
                    archives: BTreeMap::new(),
                });
            }
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let state: State =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if state.version != Self::VERSION {
            bail!(
                "{} is of version {}, which this upt does not know",
                path.display(),
                state.version
            );
        }
        for archive in state.archives.keys() {
            check_path(archive).with_context(|| format!("in {}", path.display()))?;
        }
        Ok(state)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let new = path.with_extension("new");
        write_synced(&new, &serde_json::to_vec(self)?)?;
        rename(&new, path)
    }
}

/// What an update is about, for the tasks that get the archives.
struct Update {
    http: reqwest::Client,
    upstream: String,
    /// `authors/id` in the mirror.
    archives: PathBuf,
    /// Where files are until they are complete.
    staging: PathBuf,
}

/// Keep other runs away from the mirror in `directory`, until the result is dropped.
/// Without `create`, nothing is written, and there may be no lock to take.
fn lock(directory: &Path, create: bool) -> Result<Option<fs::File>> {
    let path = directory.join(STATE_DIR).join("lock");
    let file = if create {
        create_dir_all(path.parent().unwrap())?;
        fs::File::create(&path)
    } else {
        fs::File::open(&path)
    };
    let file = match file {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound && !create => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("opening {}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => {
            bail!("{} is already being updated", directory.display())
        }
        Err(fs::TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// Remove what the index in the mirror does not refer to. Nothing is written for a
/// dry run.
fn prune_only(directory: &Path, pruning: Pruning) -> Result<()> {
    let index_path = directory.join(INDEX);
    let read = || {
        fs::read(&index_path)
            .with_context(|| format!("there is no mirror: reading {}", index_path.display()))
    };
    // Before there is anything of ours in what may not be a mirror.
    read()?;
    let _lock = lock(directory, !pruning.dry_run)?;
    let wanted = archives_of(&read()?).with_context(|| format!("in {}", index_path.display()))?;
    let state_path = directory.join(STATE_DIR).join("state.json");
    let mut state = State::load(&state_path)?;
    let pruned = prune(directory, &wanted, &mut state, pruning);
    if !pruning.dry_run {
        state.save(&state_path)?;
    }
    println!("archives: {} ({})", wanted.len(), pruned.tracked(pruning));
    pruned.finish(pruning)
}

/// Bring the mirror in `directory` up to date with `upstream`.
async fn update(
    http: reqwest::Client,
    upstream: &str,
    directory: &Path,
    pruning: Pruning,
) -> Result<()> {
    let _lock = lock(directory, true)?;
    let state_dir = directory.join(STATE_DIR);
    let state_path = state_dir.join("state.json");
    let mut state = State::load(&state_path)?;
    // This can have files of a run that was interrupted.
    let staging = state_dir.join("staging");
    match fs::remove_dir_all(&staging) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            return Err(err).with_context(|| format!("removing {}", staging.display()));
        }
        _ => {}
    }
    create_dir_all(&staging)?;

    // --- 1. the new index.
    let index_url = format!("{upstream}/{INDEX}");
    let index = fetch(&http, &index_url)
        .await
        .context("getting the package index")?;
    let wanted = archives_of(&index)
        .with_context(|| format!("in the package index of {}", printable(upstream)))?;
    let new_index = staging.join("index");
    write_synced(&new_index, &index)?;

    // --- 2. its archives.
    let update = Arc::new(Update {
        http,
        upstream: upstream.to_string(),
        archives: directory.join(ARCHIVES),
        staging,
    });
    // Before any of them is touched, so that none is forgotten if this does not get to
    // its end. That includes those that somebody else put there.
    for path in &wanted {
        state.archives.entry(path.clone()).or_default();
    }
    state.save(&state_path)?;
    let got = get_archives(&update, &wanted, &mut state).await;
    state.save(&state_path)?;
    let (downloaded, bytes) = got?;

    // --- 3. put the index in place.
    let index_path = directory.join(INDEX);
    if fs::read(&index_path).ok().as_ref() != Some(&index) {
        create_dir_all(index_path.parent().unwrap())?;
        rename(&new_index, &index_path)?;
    }

    // --- 4. remove what it does not refer to.
    let pruned = prune(directory, &wanted, &mut state, pruning);
    state.save(&state_path)?;
    let _ = fs::remove_dir_all(&update.staging);
    println!(
        "archives: {} ({downloaded} downloaded, {}; {} reused; {})",
        wanted.len(),
        human(bytes),
        wanted.len() - downloaded,
        pruned.tracked(pruning)
    );
    pruned.finish(pruning)
}

/// The archives that an index refers to, each of them once.
fn archives_of(index: &[u8]) -> Result<BTreeSet<String>> {
    let index = PackageDetails::load_bytes(index)?;
    let archives: BTreeSet<String> = index.entries().map(|e| e.path().to_string()).collect();
    if archives.is_empty() {
        // Rather than remove everything.
        bail!("there are no packages");
    }
    for path in &archives {
        check_path(path)?;
    }
    Ok(archives)
}

/// Fail unless `path` is that of something in `authors/id/`.
fn check_path(path: &str) -> Result<()> {
    let ok = path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && !part.contains(|c: char| c == '\\' || c == ':' || c.is_control())
    });
    if !ok {
        bail!("unsafe archive path {path:?}");
    }
    Ok(())
}

/// Make sure all that is `wanted` is there, and say so in `state`. Returns how many
/// archives were downloaded, and their size.
async fn get_archives(
    update: &Arc<Update>,
    wanted: &BTreeSet<String>,
    state: &mut State,
) -> Result<(usize, u64)> {
    let mut todo = wanted.iter();
    let mut tasks = JoinSet::new();
    let (mut done, mut downloaded, mut bytes) = (0, 0, 0);
    let mut failed = 0;
    let mut reported = Instant::now();
    loop {
        while tasks.len() < JOBS
            && failed < MAX_FAILURES
            && let Some(path) = todo.next()
        {
            let update = Arc::clone(update);
            let path = path.clone();
            let known = state.archives.get(&path).cloned().flatten();
            tasks.spawn(async move {
                let result = update.get(&path, known).await;
                (path, result)
            });
        }
        let Some(task) = tasks.join_next().await else {
            break;
        };
        let (path, result) = task.context("getting an archive")?;
        match result {
            Ok((known, is_new)) => {
                done += 1;
                if is_new {
                    downloaded += 1;
                    bytes += known.size;
                }
                state.archives.insert(path, Some(known));
            }
            Err(err) => {
                failed += 1;
                eprintln!("error: {path}: {err:#}");
            }
        }
        if reported.elapsed() >= PROGRESS {
            reported = Instant::now();
            eprintln!(
                "{done} of {} archives ({downloaded} downloaded, {})",
                wanted.len(),
                human(bytes)
            );
        }
    }
    if failed > 0 {
        bail!(
            "{} of {} archives are missing, so the index was not updated; \
             another run will go on from here",
            wanted.len() - done,
            wanted.len()
        );
    }
    Ok((downloaded, bytes))
}

impl Update {
    /// Make sure an archive is there. Returns what is now known of it, and whether
    /// it had to be downloaded.
    async fn get(&self, path: &str, known: Option<Known>) -> Result<(Known, bool)> {
        let file = self.archives.join(path);
        if let Some(known) = intact(&file, known) {
            return Ok((known, false));
        }

        let bytes = self.download(path).await?;
        // Unlike the path, this has no directories.
        let staged = self.staging.join(hex::encode(Sha256::digest(path)));
        write_synced(&staged, &bytes)?;
        create_dir_all(file.parent().unwrap())?;
        rename(&staged, &file)?;
        let meta = fs::metadata(&file).with_context(|| format!("reading {}", file.display()))?;
        Ok((Known::new(&meta, &bytes), true))
    }

    async fn download(&self, path: &str) -> Result<Vec<u8>> {
        // What else could be in a path has no meaning in a URL.
        let path = path
            .replace('%', "%25")
            .replace('#', "%23")
            .replace('?', "%3F");
        let url = format!("{}/{ARCHIVES}/{path}", self.upstream);
        let mut attempt = 1;
        loop {
            let result = match fetch(&self.http, &url).await {
                Ok(bytes) => check_archive(&bytes).map(|()| bytes),
                Err(err) => Err(err),
            };
            if result.is_ok() || attempt == ATTEMPTS || url.starts_with("file:") {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(500) * attempt).await;
            attempt += 1;
        }
    }
}

impl Known {
    fn new(meta: &fs::Metadata, bytes: &[u8]) -> Self {
        Known {
            size: bytes.len() as u64,
            modified: modified(meta),
            sha256: hex::encode(Sha256::digest(bytes)),
        }
    }
}

fn modified(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|time| u64::try_from(time.as_nanos()).ok())
        .unwrap_or(0)
}

/// What is known of `file` if it is there and complete: as it was, if it was
/// `known`, or else as far as can be told from the file alone.
fn intact(file: &Path, known: Option<Known>) -> Option<Known> {
    let meta = fs::metadata(file).ok().filter(fs::Metadata::is_file)?;
    if let Some(known) = &known {
        if known.size != meta.len() {
            return None;
        }
        if known.modified == modified(&meta) {
            return Some(known.clone());
        }
    }
    let bytes = fs::read(file).ok()?;
    let found = Known::new(&meta, &bytes);
    let ok = match known {
        Some(known) => known.sha256 == found.sha256,
        None => check_archive(&bytes).is_ok(),
    };
    ok.then_some(found)
}

/// Fail if `bytes` are not those of an archive, or are recognizably not all of them.
fn check_archive(bytes: &[u8]) -> Result<()> {
    let format = Format::sniff(bytes).context("this is not an archive")?;
    let complete = match format {
        // This has a checksum.
        Format::TarGz => {
            let mut decoder = flate2::read::GzDecoder::new(bytes);
            std::io::copy(&mut decoder.by_ref(), &mut std::io::sink()).is_ok()
        }
        // The end of the central directory, which only a comment can follow.
        Format::Zip => {
            let tail = &bytes[bytes.len().saturating_sub(22 + usize::from(u16::MAX))..];
            tail.windows(4).any(|w| w == b"PK\x05\x06")
        }
        Format::TarXz => bytes.ends_with(b"YZ"),
        // These have nothing at their end that is as easy to tell.
        _ => true,
    };
    if !complete {
        bail!("the archive is damaged or incomplete");
    }
    Ok(())
}

/// How pruning went. For a dry run, what would have been removed counts as such.
#[derive(Default)]
struct Pruned {
    /// Archives of the mirror.
    tracked: usize,
    /// Files that are not the mirror's.
    untracked: usize,
    failed: Vec<(PathBuf, std::io::Error)>,
}

impl Pruned {
    fn tracked(&self, pruning: Pruning) -> String {
        format!("{} {}", self.tracked, pruning.done())
    }

    /// Report the rest, and fail if something could not be removed.
    fn finish(&self, pruning: Pruning) -> Result<()> {
        if pruning.untracked {
            println!("untracked: {} {}", self.untracked, pruning.done());
        }
        if let Some((path, err)) = self.failed.first() {
            bail!(
                "{} obsolete files could not be removed, such as {}: {err}",
                self.failed.len(),
                path.display()
            );
        }
        Ok(())
    }
}

impl Pruning {
    fn done(self) -> &'static str {
        if self.dry_run { "to prune" } else { "pruned" }
    }
}

/// Remove the archives of the mirror in `directory` that are not `wanted`, and the
/// directories that leaves empty. One that cannot be removed stays in the `state`,
/// for the next run. With `--prune-untracked`, go on with what is not the mirror's.
fn prune(
    directory: &Path,
    wanted: &BTreeSet<String>,
    state: &mut State,
    pruning: Pruning,
) -> Pruned {
    let archives = directory.join(ARCHIVES);
    let mut pruned = Pruned::default();
    state.archives.retain(|path, _| {
        if wanted.contains(path) {
            return true;
        }
        let file = archives.join(path);
        if let Err(err) = check_parents(&archives, path) {
            pruned.failed.push((file, err));
            return true;
        }
        if pruning.dry_run {
            if fs::symlink_metadata(&file).is_ok() {
                println!("would prune: {ARCHIVES}/{path}");
                pruned.tracked += 1;
            }
            return true;
        }
        match fs::remove_file(&file) {
            Ok(()) => pruned.tracked += 1,
            Err(err) if err.kind() == ErrorKind::NotFound => return false,
            Err(err) => {
                pruned.failed.push((file, err));
                return true;
            }
        }
        for dir in file.ancestors().skip(1).take_while(|dir| *dir != archives) {
            // Fails if there is anything in it.
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
        false
    });
    if pruning.untracked {
        // What is still in the state and not wanted was dealt with above.
        let mut keep: HashSet<PathBuf> = wanted
            .iter()
            .chain(state.archives.keys())
            .map(|path| Path::new(ARCHIVES).join(path))
            .collect();
        keep.insert(PathBuf::from(INDEX));
        let parents = keep
            .iter()
            .flat_map(|path| path.ancestors().skip(1))
            .map(Path::to_path_buf)
            .collect();
        let sweep = Sweep {
            directory,
            keep,
            parents,
            dry_run: pruning.dry_run,
        };
        for dir in PRUNE_UNTRACKED {
            // Not a symbolic link, as anywhere below.
            if fs::symlink_metadata(directory.join(dir)).is_ok_and(|meta| meta.is_dir()) {
                sweep.run(Path::new(dir), &mut pruned);
            }
        }
    }
    pruned
}

/// Fail if a directory that `path` has below `archives` is a symbolic link, as what
/// that leads to is not the mirror's to remove. `archives` itself can be one, to have
/// them elsewhere.
fn check_parents(archives: &Path, path: &str) -> std::io::Result<()> {
    let parents: Vec<&Path> = Path::new(path)
        .ancestors()
        .skip(1)
        .filter(|parent| !parent.as_os_str().is_empty())
        .collect();
    // From the top, so as not to look through a link.
    for parent in parents.into_iter().rev() {
        match fs::symlink_metadata(archives.join(parent)) {
            Ok(meta) if meta.is_symlink() => {
                let message = format!("{} is a symbolic link", parent.display());
                return Err(std::io::Error::other(message));
            }
            Ok(_) => {}
            // Then neither is the archive.
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Removes everything from directories in a mirror's `directory` that is not part of
/// it.
struct Sweep<'a> {
    directory: &'a Path,
    /// What is part of it, relative to the directory.
    keep: HashSet<PathBuf>,
    /// The directories which that is in.
    parents: HashSet<PathBuf>,
    dry_run: bool,
}

impl Sweep<'_> {
    /// Remove what is in `dir`, which is relative to the directory.
    fn run(&self, dir: &Path, pruned: &mut Pruned) {
        let path = self.directory.join(dir);
        let entries: std::io::Result<Vec<_>> = fs::read_dir(&path).and_then(Iterator::collect);
        let mut entries = match entries {
            Ok(entries) => entries,
            Err(err) => {
                pruned.failed.push((path, err));
                return;
            }
        };
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let relative = dir.join(entry.file_name());
            if self.keep.contains(&relative) {
                continue;
            }
            let is_parent = self.parents.contains(&relative);
            // Not for a symbolic link. What that leads to is left alone, and if
            // the mirror's files are there, so is the link.
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir {
                self.run(&relative, pruned);
            }
            if is_parent {
                continue;
            }
            let path = entry.path();
            if self.dry_run {
                let end = if is_dir { "/" } else { "" };
                println!("would prune: {}{end}", relative.display());
            } else if let Err(err) = remove(&path, is_dir) {
                // The reason for this one was reported already.
                if err.kind() != ErrorKind::DirectoryNotEmpty {
                    pruned.failed.push((path, err));
                }
                continue;
            }
            pruned.untracked += usize::from(!is_dir);
        }
    }
}

fn remove(path: &Path, is_dir: bool) -> std::io::Result<()> {
    if is_dir {
        return fs::remove_dir(path);
    }
    // On Windows, a symbolic link to a directory is removed like one.
    fs::remove_file(path).or_else(|err| {
        if cfg!(windows) && path.is_symlink() {
            fs::remove_dir(path)
        } else {
            Err(err)
        }
    })
}

fn create_dir_all(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).with_context(|| format!("moving {} to {}", from.display(), to.display()))
}

/// Write a file and wait until it is on the disk, so that it is complete once it has
/// its final name, whatever happens.
fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let write = || {
        let mut file = fs::File::create(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    };
    write().with_context(|| format!("writing {}", path.display()))
}

fn human(bytes: u64) -> String {
    let mut size = bytes as f64;
    for unit in ["B", "KiB", "MiB"] {
        if size < 1024.0 {
            let digits = usize::from(unit != "B");
            return format!("{size:.digits$} {unit}");
        }
        size /= 1024.0;
    }
    format!("{size:.1} GiB")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory that is removed again.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let name = format!("upt-minicpan-{tag}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn gz(content: &str) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        encoder.write_all(content.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn url(dir: &Path) -> String {
        Url::from_file_path(dir).unwrap().to_string()
    }

    #[test]
    fn the_upstream_is_the_configured_mirror_unless_overridden() {
        let (dest, default) = (Path::new("/nonexistent/a"), Path::new("/nonexistent/b"));
        let choose =
            |explicit| choose_upstream(explicit, "https://cpan.test/", dest, Some(default));
        let expected = ("https://cpan.test".to_string(), false);
        assert_eq!(choose(None).unwrap(), expected);
        let expected = ("ftp://other.test/CPAN".to_string(), false);
        assert_eq!(choose(Some("ftp://other.test/CPAN/")).unwrap(), expected);
    }

    #[test]
    fn a_mirror_is_not_its_own_upstream() {
        let tmp = TempDir::new("self");
        let dest = tmp.0.join("mirror");
        let default = tmp.0.join("home/minicpan");
        let builtin = (
            DEFAULT_MIRROR_BASE_URL.trim_end_matches('/').to_string(),
            true,
        );
        let same = [
            url(&dest),
            format!("{}/", url(&dest)),
            url(&dest).replace("file://", "file://localhost"),
            url(&dest).replace("/mirror", "/%6Dirror"),
            dest.display().to_string(),
            format!("{}/x/../mirror/.", tmp.0.display()),
        ];
        // Before it exists, and after.
        for _ in 0..2 {
            for spec in &same {
                let configured = choose_upstream(None, spec, &dest, Some(&default));
                assert_eq!(configured.unwrap(), builtin, "{spec}");
                let explicit = choose_upstream(Some(spec), "https://x/", &dest, Some(&default));
                let err = explicit.unwrap_err().to_string();
                assert!(err.contains("its own upstream"), "{spec}: {err}");
            }
            fs::create_dir_all(&dest).unwrap();
            fs::create_dir_all(tmp.0.join("x")).unwrap();
        }

        // The default mirror is not taken for an upstream, unless that is asked for.
        let spec = url(&default);
        let configured = choose_upstream(None, &spec, &dest, Some(&default));
        assert_eq!(configured.unwrap(), builtin);
        let explicit = choose_upstream(Some(&spec), "https://x/", &dest, Some(&default));
        assert_eq!(explicit.unwrap(), (spec, false));

        // Another local mirror is fine.
        let other = url(&tmp.0.join("other"));
        let configured = choose_upstream(None, &other, &dest, Some(&default));
        assert_eq!(configured.unwrap(), (other, false));
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_is_recognized_through_a_symbolic_link() {
        let tmp = TempDir::new("link");
        let dest = tmp.0.join("real/mirror");
        fs::create_dir_all(tmp.0.join("real")).unwrap();
        std::os::unix::fs::symlink(tmp.0.join("real"), tmp.0.join("link")).unwrap();
        let spec = url(&tmp.0.join("link/mirror"));
        assert!(choose_upstream(Some(&spec), "https://x/", &dest, None).is_err());
        assert!(choose_upstream(None, &spec, &dest, None).unwrap().1);
    }

    #[test]
    fn prune_untracked_refuses_what_is_no_mirror() {
        let tmp = TempDir::new("guard");
        let mirror = tmp.0.join("mirror");
        let check = || check_prune_untracked(&mirror);
        check().unwrap();
        fs::create_dir_all(&mirror).unwrap();
        fs::write(mirror.join("thesis.txt"), "").unwrap();
        check().unwrap();
        for dir in ["authors", "modules"] {
            fs::create_dir(mirror.join(dir)).unwrap();
            let err = check().unwrap_err().to_string();
            assert!(err.contains("not a complete mirror") && err.contains(dir));
            fs::remove_dir(mirror.join(dir)).unwrap();
        }
        fs::create_dir(mirror.join("modules")).unwrap();
        fs::write(mirror.join(INDEX), "").unwrap();
        check().unwrap();
    }

    #[test]
    fn credentials_are_not_printed() {
        assert_eq!(printable("ftp://me:pw@host/CPAN"), "ftp://host/CPAN");
        assert_eq!(printable("https://host/CPAN"), "https://host/CPAN");
    }

    #[test]
    fn archive_paths_stay_in_the_mirror() {
        for path in ["A/AB/ABC/Foo-1.0.tar.gz", "A/AB/ABC/sub/Foo-1.0+x.zip"] {
            check_path(path).unwrap();
        }
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "A/../../x",
            "A//x",
            "A/./x",
            "A/",
            "A\\..\\x",
            "C:/x",
        ] {
            assert!(check_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn damaged_archives_are_recognized() {
        let mut long = String::new();
        for n in 0..5000 {
            long.push_str(&n.to_string());
        }
        let whole = gz(&long);
        check_archive(&whole).unwrap();
        assert!(check_archive(&whole[..whole.len() - 1]).is_err());
        assert!(check_archive(&whole[..whole.len() / 2]).is_err());
        let mut flipped = whole;
        let middle = flipped.len() / 2;
        flipped[middle] ^= 1;
        assert!(check_archive(&flipped).is_err());

        for not in [&b""[..], b"<html>Not found</html>"] {
            assert!(check_archive(not).is_err());
        }
        assert!(check_archive(b"PK\x03\x04 and no more").is_err());
        check_archive(b"PK\x03\x04 ... PK\x05\x06 ... a comment").unwrap();
        assert!(check_archive(b"\xfd7zXZ\0 and no more").is_err());
        check_archive(b"\xfd7zXZ\0 ... YZ").unwrap();
        check_archive(b"BZh91AY").unwrap();
    }

    #[test]
    fn an_archive_is_only_read_if_it_may_have_changed() {
        let tmp = TempDir::new("intact");
        let file = tmp.0.join("a.tar.gz");
        let write = |bytes: &[u8]| {
            fs::write(&file, bytes).unwrap();
            modified(&fs::metadata(&file).unwrap())
        };
        write(&gz("one"));
        let known = intact(&file, None).unwrap();

        // Another of the same size. That is noticed, but not if the time says that
        // there is nothing to notice.
        let other = gz("two");
        assert_eq!(other.len() as u64, known.size);
        let time = write(&other);
        let old = Known {
            modified: time ^ 1,
            ..known.clone()
        };
        assert_eq!(intact(&file, Some(old)), None);
        let same = Known {
            modified: time,
            ..known.clone()
        };
        assert_eq!(intact(&file, Some(same.clone())), Some(same));

        // The same file with another time is fine.
        let time = write(&gz("one"));
        let old = Known {
            modified: time ^ 1,
            ..known
        };
        assert_eq!(intact(&file, Some(old)).unwrap().modified, time);

        write(b"\x1f\x8b no");
        assert_eq!(intact(&file, None), None);
        assert_eq!(intact(&tmp.0, None), None);
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(5 << 30), "5.0 GiB");
    }
}
