//! Integration tests for `upt minicpan`.
//!
//! The upstream is a small synthetic mirror in a directory, reached with a
//! `file://` URL or through a throwaway HTTP server. The config names a dead host
//! as the CPAN mirror, so nothing here gets to the real one.
//!
//! Installing from the result requires `perl`, `make` and `tar` on `PATH`, and
//! `cpanm` for the part about that; those are skipped otherwise. With
//! `UPT_TEST_REQUIRE_CPANM` set, as in CI, they fail instead.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use cpan_packagedetails::{Entry, PackageDetails};

const INDEX: &str = "modules/02packages.details.txt.gz";

/// A self-deleting scratch directory under the system temp dir.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The `CHECKSUMS` for these files, by name and content. PAUSE signs those it makes; the
/// signature here is not a real one.
fn checksums(files: &[(&str, &[u8])], signed: bool) -> String {
    use sha2::{Digest, Sha256};
    let mut entries = String::new();
    for (name, content) in files {
        let sha256 = hex::encode(Sha256::digest(content));
        let size = content.len();
        entries += &format!(
            "  '{name}' => {{\n    'sha256' => '{sha256}',\n    'size' => {size}\n  }},\n"
        );
    }
    let text = format!("# CHECKSUMS file written by a test\n$cksum = {{\n{entries}}};\n");
    if !signed {
        return text;
    }
    format!(
        "0&&<<''; # this PGP-signed message is also valid perl\n\
         -----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\n{text}__END__\n\
         -----BEGIN PGP SIGNATURE-----\n\nnot really\n-----END PGP SIGNATURE-----\n"
    )
}

/// An upstream, a home directory and a mirror to be.
struct Fixture {
    tmp: TempDir,
    upstream: PathBuf,
    mirror: PathBuf,
}

/// How a command went.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn new(cmd: &mut Command) -> Self {
        let out = cmd.output().expect("run the command");
        Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn show(&self) -> String {
        format!("{:?}\n{}\n{}", self.code, self.stdout, self.stderr)
    }

    /// Assert that the command failed, and mentions `what` on standard error.
    fn failed(&self, what: &str) {
        assert_eq!(self.code, Some(1), "{}", self.show());
        assert!(self.stderr.contains(what), "{what}: {}", self.show());
    }

    /// Assert that this many archives were downloaded, reused and pruned.
    fn counts(&self, downloaded: usize, reused: usize, pruned: usize) {
        assert_eq!(self.code, Some(0), "{}", self.show());
        let total = downloaded + reused;
        let start = format!("archives: {total} ({downloaded} downloaded, ");
        let end = format!("; {reused} reused; {pruned} pruned)");
        let found = self
            .stdout
            .lines()
            .any(|line| line.starts_with(&start) && line.ends_with(&end));
        assert!(found, "{start}...{end}: {}", self.show());
    }
}

fn gz(content: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    encoder.write_all(content.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn file_url(dir: &Path) -> String {
    reqwest::Url::from_file_path(dir).unwrap().to_string()
}

/// The files under `dir`, by their path relative to it.
fn files(dir: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                let path = path.strip_prefix(root).unwrap();
                found.insert(path.to_str().unwrap().replace('\\', "/"));
            }
        }
    }
    let mut found = BTreeSet::new();
    walk(dir, dir, &mut found);
    found
}

const ONE: &str = "A/AC/ACME/One-1.00.tar.gz";
const TWO: &str = "A/AC/ACME/Two-1.00.tgz";
const TWO_NEW: &str = "A/AC/ACME/Two-1.01.tgz";
const ZIP: &str = "B/BO/BOB/sub/Zip-1.00.zip";
const ZIP_SUMS: &str = "authors/id/B/BO/BOB/sub/CHECKSUMS";

impl Fixture {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("upt-minicpan-it-{tag}-{}-{nanos}", std::process::id());
        let tmp = std::env::temp_dir().join(name);
        std::fs::create_dir_all(tmp.join("home")).unwrap();
        std::fs::write(
            tmp.join("config.toml"),
            "[cpan]\nmirror-base-url = \"http://127.0.0.1:1/\"\n",
        )
        .unwrap();
        Fixture {
            upstream: tmp.join("upstream"),
            mirror: tmp.join("mirror"),
            tmp: TempDir(tmp),
        }
    }

    /// One with the usual upstream: `ONE` has two packages, and there is an
    /// archive that the index does not have.
    fn usual(tag: &str) -> Self {
        let fixture = Fixture::new(tag);
        fixture.archive(ONE);
        fixture.archive(TWO);
        write(
            &fixture.upstream.join("authors/id").join(ZIP),
            b"PK\x03\x04 PK\x05\x06",
        );
        fixture.archive("A/AC/ACME/One-0.99.tar.gz");
        fixture.index(&[("One", ONE), ("One::More", ONE), ("Two", TWO), ("Zip", ZIP)]);
        fixture
    }

    /// Put an archive in the upstream.
    fn archive(&self, path: &str) {
        write(&self.upstream.join("authors/id").join(path), &gz(path));
    }

    /// Write the upstream's `CHECKSUMS` for what is in each directory with archives.
    /// Only those of `LOCAL` are not signed.
    fn checksums(&self) {
        let root = self.upstream.join("authors/id");
        let mut dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for path in files(&root) {
            let (dir, name) = path.rsplit_once('/').unwrap();
            if name != "CHECKSUMS" {
                dirs.entry(dir.to_string()).or_default().push(name.into());
            }
        }
        for (dir, names) in dirs {
            let content = |name| std::fs::read(root.join(&dir).join(name)).unwrap();
            let contents: Vec<Vec<u8>> = names.iter().map(content).collect();
            let files: Vec<(&str, &[u8])> = names
                .iter()
                .zip(&contents)
                .map(|(name, content)| (name.as_str(), content.as_slice()))
                .collect();
            let text = checksums(&files, !dir.ends_with("/LOCAL"));
            std::fs::write(root.join(&dir).join("CHECKSUMS"), text).unwrap();
        }
    }

    /// Give the upstream an index with these packages and archives, and `CHECKSUMS` for
    /// all the archives it has by now.
    fn index(&self, packages: &[(&str, &str)]) {
        let mut index = PackageDetails::new();
        for (package, path) in packages {
            let entry = Entry::new(*package, Some("1.00".to_string()), *path);
            index.add_entry(entry).unwrap();
        }
        write(&self.upstream.join(INDEX), &index.to_gz_bytes().unwrap());
        self.checksums();
    }

    fn upt(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        cmd.arg("--config").arg(self.tmp.0.join("config.toml"));
        self.offline(&mut cmd);
        cmd
    }

    /// Keep `cmd` away from the user's files and the network.
    fn offline(&self, cmd: &mut Command) {
        let home = self.tmp.0.join("home");
        for name in ["XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
            cmd.env(name, home.join(name));
        }
        cmd.env("HOME", &home).env("no_proxy", "127.0.0.1");
        for name in ["http_proxy", "https_proxy", "all_proxy"] {
            cmd.env(name, "http://127.0.0.1:1/");
        }
        for name in [
            "PERL5LIB",
            "PERLLIB",
            "PERL_MM_OPT",
            "PERL_MB_OPT",
            "PERL_LOCAL_LIB_ROOT",
            "PERL_CPANM_OPT",
            "PERL_CPANM_HOME",
        ] {
            cmd.env_remove(name);
        }
    }

    /// Run `upt minicpan` with `args` for the mirror.
    fn minicpan(&self, args: &[&str]) -> Ran {
        let mut cmd = self.upt();
        cmd.arg("minicpan").args(args).arg("--directory");
        Ran::new(cmd.arg(&self.mirror))
    }

    fn update_from(&self, upstream: &str) -> Ran {
        self.minicpan(&["--mirror-base-url", upstream])
    }

    fn update(&self) -> Ran {
        self.update_with(&[])
    }

    fn update_with(&self, args: &[&str]) -> Ran {
        let upstream = file_url(&self.upstream);
        self.minicpan(&[&["--mirror-base-url", upstream.as_str()], args].concat())
    }

    fn in_mirror(&self, path: &str) -> PathBuf {
        self.mirror.join("authors/id").join(path)
    }

    /// The directories in the mirror that have `CHECKSUMS`.
    fn sums(&self) -> Vec<String> {
        files(&self.mirror.join("authors/id"))
            .iter()
            .filter_map(|path| path.strip_suffix("/CHECKSUMS"))
            .map(str::to_string)
            .collect()
    }

    /// Assert that the `CHECKSUMS` in `dir` are those that the upstream has.
    fn same_sums(&self, dir: &str) {
        let path = format!("authors/id/{dir}/CHECKSUMS");
        let read = |root: &Path| std::fs::read(root.join(&path)).unwrap();
        assert!(read(&self.mirror) == read(&self.upstream), "{dir}");
    }

    /// Assert that the mirror has the upstream's index and exactly these archives, and
    /// `CHECKSUMS` for all that the index has.
    fn has(&self, archives: &[&str]) {
        let read = |dir: &Path| std::fs::read(dir.join(INDEX)).unwrap();
        assert!(read(&self.mirror) == read(&self.upstream), "another index");
        self.has_archives(archives);
        let index = PackageDetails::load_bytes(&read(&self.mirror)).unwrap();
        for entry in index.entries() {
            let sums = self.in_mirror(entry.path()).with_file_name("CHECKSUMS");
            assert!(sums.is_file(), "{}", sums.display());
        }
    }

    fn has_archives(&self, archives: &[&str]) {
        let expected: BTreeSet<String> = archives.iter().map(|path| path.to_string()).collect();
        let mut found = files(&self.mirror.join("authors/id"));
        found.retain(|path| !path.ends_with("/CHECKSUMS"));
        assert_eq!(found, expected);
    }
}

#[test]
fn has_only_the_index_and_its_archives() {
    let fixture = Fixture::usual("create");
    let ran = fixture.update();
    ran.counts(3, 0, 0);
    fixture.has(&[ONE, TWO, ZIP]);
    let one = std::fs::read(fixture.in_mirror(ONE)).unwrap();
    assert_eq!(one, gz(ONE));

    // Nothing of the update is left, except for what the next one needs.
    let state = files(&fixture.mirror.join(".upt-minicpan"));
    let expected = ["lock", "state.json"].map(str::to_string);
    assert_eq!(state, BTreeSet::from(expected));
    assert_eq!(files(&fixture.mirror).len(), 3 + 2 + 1 + 2);
}

#[test]
fn updates_incrementally() {
    let fixture = Fixture::usual("update");
    fixture.update().counts(3, 0, 0);
    // Not one of the mirror's, so it is not to be removed.
    let own = "A/AC/ACME/One-0.98.tar.gz";
    write(&fixture.in_mirror(own), &gz("mine"));
    write(&fixture.mirror.join("RECENT"), b"mine");

    // What is there is not even looked for upstream.
    std::fs::remove_file(fixture.upstream.join("authors/id").join(ONE)).unwrap();
    fixture.update().counts(0, 3, 0);
    fixture.has(&[ONE, TWO, ZIP, own]);

    // A release replaces another, and one is gone with its directories.
    fixture.archive(TWO_NEW);
    fixture.index(&[("One", ONE), ("Two", TWO_NEW)]);
    fixture.update().counts(1, 1, 2);
    fixture.has(&[ONE, TWO_NEW, own]);
    assert!(!fixture.mirror.join("authors/id/B").exists());
    assert!(fixture.mirror.join("RECENT").exists());
}

/// Such as by a tool like `CPAN::Mini`.
#[test]
fn takes_over_archives_that_are_there() {
    let fixture = Fixture::usual("adopt");
    write(&fixture.in_mirror(ONE), &gz(ONE));
    let whole = gz(TWO);
    write(&fixture.in_mirror(TWO), &whole[..whole.len() / 2]);
    let old = "A/AC/ACME/Old-1.00.tar.gz";
    write(&fixture.in_mirror(old), &gz(old));
    fixture.update().counts(2, 1, 0);
    fixture.has(&[ONE, TWO, ZIP, old]);
    assert_eq!(std::fs::read(fixture.in_mirror(TWO)).unwrap(), whole);

    // From here on, those are the mirror's.
    fixture.index(&[("Zip", ZIP)]);
    fixture.update().counts(0, 1, 2);
    fixture.has(&[ZIP, old]);
}

/// Even if the run that takes them over does not get to its end.
#[test]
fn remembers_archives_it_was_taking_over() {
    let fixture = Fixture::usual("interrupted");
    let old = "A/AC/ACME/Old-1.00.tar.gz";
    write(&fixture.in_mirror(ONE), b"damaged");
    write(&fixture.in_mirror(TWO), &gz(TWO));
    write(&fixture.in_mirror(old), &gz(old));

    // The upstream never gets to send the last one.
    let base = serve(fixture.upstream.clone(), Some(ZIP));
    let mut cmd = fixture.upt();
    cmd.args(["minicpan", "--mirror-base-url", &base, "--directory"]);
    cmd.stdout(std::process::Stdio::null());
    let mut child = cmd.arg(&fixture.mirror).spawn().unwrap();
    let start = std::time::Instant::now();
    let repaired = || std::fs::read(fixture.in_mirror(ONE)).unwrap() == gz(ONE);
    while !repaired() && start.elapsed().as_secs() < 30 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(repaired());
    assert!(!fixture.mirror.join(INDEX).exists());

    // Now nothing refers to them anymore. Nothing ever did to the old one.
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.index(&[("New", new)]);
    fixture.update().counts(1, 0, 2);
    fixture.has(&[new, old]);
}

#[test]
fn replaces_archives_that_were_damaged() {
    let fixture = Fixture::usual("damaged");
    fixture.update().counts(3, 0, 0);
    std::fs::write(fixture.in_mirror(ONE), "").unwrap();
    std::fs::remove_file(fixture.in_mirror(TWO)).unwrap();
    fixture.update().counts(2, 1, 0);
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), gz(ONE));
    fixture.has(&[ONE, TWO, ZIP]);
}

/// Change `file`, but not its size or modification time.
fn corrupt(file: &Path) -> Vec<u8> {
    let middle = std::fs::read(file).unwrap().len() / 2;
    corrupt_at(file, middle)
}

fn corrupt_at(file: &Path, position: usize) -> Vec<u8> {
    let modified = std::fs::metadata(file).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(file).unwrap();
    bytes[position] ^= 1;
    std::fs::write(file, &bytes).unwrap();
    let open = std::fs::File::options().write(true).open(file).unwrap();
    open.set_modified(modified).unwrap();
    drop(open);
    assert_eq!(
        std::fs::metadata(file).unwrap().modified().unwrap(),
        modified
    );
    bytes
}

#[test]
fn verify_finds_what_an_update_does_not_look_for() {
    let fixture = Fixture::usual("verify");
    fixture.update().counts(3, 0, 0);
    let sums = fixture.mirror.join(ZIP_SUMS);
    let good = std::fs::read(&sums).unwrap();
    let bad = corrupt(&fixture.in_mirror(ONE));
    // Not where the checksum of the archive is, which is always looked at.
    let signature = String::from_utf8_lossy(&good).find("not really").unwrap();
    let bad_sums = corrupt_at(&sums, signature);

    // It looks the same.
    let ran = fixture.update();
    ran.counts(0, 3, 0);
    assert!(!ran.stdout.contains("verified"), "{}", ran.show());
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), bad);
    assert_eq!(std::fs::read(&sums).unwrap(), bad_sums);

    let ran = fixture.update_with(&["--verify"]);
    ran.counts(1, 2, 0);
    let listed = |ran: &Ran| -> Vec<String> {
        let lines = ran.stderr.lines();
        lines
            .filter_map(|line| line.strip_prefix("damaged: "))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        listed(&ran),
        [ONE, "B/BO/BOB/sub/CHECKSUMS"],
        "{}",
        ran.show()
    );
    let line = "verified: 2 damaged files were replaced\n";
    assert!(ran.stdout.contains(line), "{}", ran.show());
    assert!(!ran.stderr.contains("warning"), "{}", ran.show());
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), gz(ONE));
    assert_eq!(std::fs::read(&sums).unwrap(), good);
    fixture.has(&[ONE, TWO, ZIP]);

    // There is nothing to download if nothing is wrong.
    std::fs::remove_dir_all(fixture.upstream.join("authors")).unwrap();
    let ran = fixture.update_with(&["--verify"]);
    ran.counts(0, 3, 0);
    assert!(listed(&ran).is_empty(), "{}", ran.show());
    let line = "verified: 0 damaged files were replaced\n";
    assert!(ran.stdout.contains(line), "{}", ran.show());

    // After that, an update is as quick as before.
    let bad = corrupt(&fixture.in_mirror(TWO));
    fixture.update().counts(0, 3, 0);
    assert_eq!(std::fs::read(fixture.in_mirror(TWO)).unwrap(), bad);
}

#[test]
fn what_cannot_be_repaired_is_not_forgotten() {
    let fixture = Fixture::usual("unrepaired");
    fixture.update().counts(3, 0, 0);
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();
    let bad = corrupt(&fixture.in_mirror(ONE));
    let upstream = fixture.upstream.join("authors/id").join(ONE);

    // There is something new, and TWO is obsolete.
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.index(&[("One", ONE), ("Zip", ZIP), ("New", new)]);
    let unchanged = || {
        assert_eq!(std::fs::read(fixture.mirror.join(INDEX)).unwrap(), index);
        assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), bad);
        assert!(fixture.in_mirror(TWO).exists());
    };
    // Neither if there is no replacement, nor if that is no good.
    std::fs::remove_file(&upstream).unwrap();
    for args in [&["--verify"][..], &["--verify", "--prune-untracked"], &[]] {
        let ran = fixture.update_with(args);
        ran.failed("1 of 3 archives are missing or damaged, so the index was not updated");
        assert!(ran.stderr.contains(&format!("error: {ONE}: ")));
        unchanged();
        let whole = gz(ONE);
        std::fs::write(&upstream, &whole[..whole.len() / 2]).unwrap();
    }

    // An update without --verify knows about it, too.
    std::fs::write(&upstream, gz(ONE)).unwrap();
    fixture.update().counts(1, 2, 1);
    fixture.has(&[ONE, ZIP, new]);
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), gz(ONE));
}

/// One was accepted by a tool or `upt` that has no checksum of it.
#[test]
fn verify_takes_archives_that_nothing_is_known_of() {
    let fixture = Fixture::usual("unknown");
    fixture.update().counts(3, 0, 0);
    std::fs::remove_file(fixture.mirror.join(".upt-minicpan/state.json")).unwrap();
    // This is recognizably damaged.
    corrupt(&fixture.in_mirror(ONE));
    let ran = fixture.update_with(&["--verify"]);
    ran.counts(1, 2, 0);
    assert!(ran.stderr.contains(&format!("damaged: {ONE}\n")));
    fixture.has(&[ONE, TWO, ZIP]);

    // From here on, there is one for each. This one is still complete, as far as that goes.
    let zip = fixture.in_mirror(ZIP);
    let modified = std::fs::metadata(&zip).unwrap().modified().unwrap();
    std::fs::write(&zip, b"PK\x03\x04!PK\x05\x06").unwrap();
    let open = std::fs::File::options().write(true).open(&zip).unwrap();
    open.set_modified(modified).unwrap();
    drop(open);
    fixture.update_with(&["--verify"]).counts(1, 2, 0);
    assert_eq!(std::fs::read(&zip).unwrap(), b"PK\x03\x04 PK\x05\x06");
}

#[test]
fn another_archive_is_only_accepted_if_the_checksums_have_it() {
    let fixture = Fixture::usual("changed");
    fixture.update().counts(3, 0, 0);
    let other = gz("another release by the same name");
    let upstream = fixture.upstream.join("authors/id").join(ONE);
    std::fs::write(&upstream, &other).unwrap();
    // What is here is fine, so it stays.
    fixture.update_with(&["--verify"]).counts(0, 3, 0);
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), gz(ONE));

    // The upstream still has the checksum of the one before, or none at all. There is
    // something new, and TWO is obsolete.
    let bad = corrupt(&fixture.in_mirror(ONE));
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.index(&[("One", ONE), ("Zip", ZIP), ("New", new)]);
    let sums = fixture.upstream.join("authors/id/A/AC/ACME/CHECKSUMS");
    let fresh = std::fs::read(&sums).unwrap();
    std::fs::write(&upstream, gz(ONE)).unwrap();
    fixture.checksums();
    std::fs::write(&upstream, &other).unwrap();
    for args in [&["--verify"][..], &[]] {
        let ran = fixture.update_with(args);
        ran.failed("does not have the checksum that the upstream has for it");
        ran.failed("1 of 3 archives are missing or damaged");
        assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), bad);
        assert_eq!(std::fs::read(fixture.mirror.join(INDEX)).unwrap(), index);
        assert!(fixture.in_mirror(TWO).exists());
    }
    std::fs::remove_file(&sums).unwrap();
    fixture.update().failed("its checksum is not known");
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), bad);

    // An update that goes on with what was not repaired tells about it as well.
    std::fs::write(&sums, fresh).unwrap();
    let ran = fixture.update();
    ran.counts(1, 2, 1);
    let message = format!("warning: {ONE} was replaced with another file than it was before");
    assert!(ran.stderr.contains(&message), "{}", ran.show());
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), other);
    fixture.has(&[ONE, ZIP, new]);
    fixture.same_sums("A/AC/ACME");

    // Nor is it only for one that was marked before.
    corrupt(&fixture.in_mirror(ONE));
    std::fs::write(&upstream, gz("yet another")).unwrap();
    fixture.checksums();
    let ran = fixture.update_with(&["--verify"]);
    ran.counts(1, 2, 0);
    assert!(ran.stderr.contains(&message), "{}", ran.show());
}

/// Serve the files in `dir` like [`serve`] does, but for the first requests of `path` these
/// `bodies`, one after the other. Also returns how many requests of it there were.
fn serve_in_turn(
    dir: PathBuf,
    path: &'static str,
    bodies: Vec<Vec<u8>>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut start = [0; 512];
            let length = stream.peek(&mut start).unwrap();
            let start = String::from_utf8_lossy(&start[..length]).into_owned();
            let is_it = start.split(' ').nth(1).is_some_and(|p| p.ends_with(path));
            let n = is_it.then(|| counted.fetch_add(1, Ordering::SeqCst));
            let Some(body) = n.and_then(|n| bodies.get(n)) else {
                let dir = dir.clone();
                std::thread::spawn(move || answer(stream, &dir, None));
                continue;
            };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let length = body.len();
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (base, count)
}

#[test]
fn other_archives_are_published_with_the_checksums_they_were_compared_with() {
    use std::sync::atomic::Ordering;
    const SUMS: &str = "authors/id/A/AC/ACME/CHECKSUMS";
    let fixture = Fixture::usual("snapshot");
    fixture.update().counts(3, 0, 0);
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();
    let old_sums = std::fs::read(fixture.mirror.join(SUMS)).unwrap();
    let state = || {
        let state = std::fs::read(fixture.mirror.join(".upt-minicpan/state.json")).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
        [ONE, TWO].map(|path| state["archives"][path]["sha256"].clone())
    };
    let known = state();

    // Both are damaged here, and others upstream.
    let bad = [ONE, TWO].map(|path| corrupt(&fixture.in_mirror(path)));
    let upstream = |path: &str| fixture.upstream.join("authors/id").join(path);
    let others = [gz("another One"), gz("another Two")];
    let sums_with = |one: &[u8], two: &[u8]| {
        std::fs::write(upstream(ONE), one).unwrap();
        std::fs::write(upstream(TWO), two).unwrap();
        fixture.checksums();
        std::fs::read(fixture.upstream.join(SUMS)).unwrap()
    };
    let only_one = sums_with(&others[0], &gz(TWO));
    let only_two = sums_with(&gz(ONE), &others[1]);
    let neither = sums_with(&gz(ONE), &gz(TWO));
    let both = sums_with(&others[0], &others[1]);
    // Something is new, too, and nothing of that is published if this fails.
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.index(&[("One", ONE), ("Two", TWO), ("New", new)]);
    let unchanged = || {
        for (path, bad) in [ONE, TWO].iter().zip(&bad) {
            assert_eq!(&std::fs::read(fixture.in_mirror(path)).unwrap(), bad);
        }
        assert_eq!(std::fs::read(fixture.mirror.join(INDEX)).unwrap(), index);
        assert_eq!(std::fs::read(fixture.mirror.join(SUMS)).unwrap(), old_sums);
        assert!(fixture.in_mirror(ZIP).exists());
        assert_eq!(state(), known);
    };

    // No copy has both, though each of them is in one.
    let bodies = vec![only_one.clone(), only_two, only_one];
    let (base, _) = serve_in_turn(fixture.upstream.clone(), SUMS, bodies);
    let ran = fixture.minicpan(&["--verify", "--mirror-base-url", &base]);
    ran.failed("does not have the checksum that the upstream has for it");
    unchanged();

    // Both are fine, but something else cannot be had.
    let carol = fixture.upstream.join("authors/id/C/CA/CAROL/CHECKSUMS");
    let carols = std::fs::read(&carol).unwrap();
    std::fs::remove_file(&carol).unwrap();
    let ran = fixture.update();
    ran.failed("1 of 2 checksums are missing or damaged");
    assert!(!ran.stderr.contains("was replaced"), "{}", ran.show());
    unchanged();
    std::fs::write(&carol, carols).unwrap();

    // The first copy is the only one that has them.
    let bodies = vec![both.clone(), neither.clone(), neither];
    let (base, count) = serve_in_turn(fixture.upstream.clone(), SUMS, bodies);
    let ran = fixture.minicpan(&["--verify", "--mirror-base-url", &base]);
    ran.counts(2, 1, 1);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    for (path, other) in [ONE, TWO].iter().zip(&others) {
        assert_eq!(&std::fs::read(fixture.in_mirror(path)).unwrap(), other);
        let message = format!("warning: {path} was replaced");
        assert!(ran.stderr.contains(&message), "{}", ran.show());
    }
    assert!(!ran.stderr.contains("right checksum"), "{}", ran.show());
    assert_eq!(std::fs::read(fixture.mirror.join(SUMS)).unwrap(), both);
    assert_ne!(state(), known);
    fixture.has(&[ONE, TWO, new]);
    fixture.update().counts(0, 3, 0);
}

/// The new ones are complete by then, but not in place.
#[test]
fn checksums_that_were_not_replaced_are_not_trusted() {
    const ACME: &str = "authors/id/A/AC/ACME/CHECKSUMS";
    for how in ["download", "publish"] {
        let fixture = Fixture::usual(&format!("unpublished-{how}"));
        fixture.update().counts(3, 0, 0);
        let sums = fixture.mirror.join(ZIP_SUMS);
        let good = std::fs::read(&sums).unwrap();
        let signature = String::from_utf8_lossy(&good).find("not really").unwrap();
        let bad = corrupt_at(&sums, signature);

        // The other one cannot be had, or cannot be replaced.
        let acme = std::fs::read(fixture.upstream.join(ACME)).unwrap();
        std::fs::remove_file(fixture.mirror.join(ACME)).unwrap();
        if how == "download" {
            std::fs::remove_file(fixture.upstream.join(ACME)).unwrap();
        } else {
            write(&fixture.mirror.join(ACME).join("x"), b"mine");
        }
        let ran = fixture.update_with(&["--verify"]);
        ran.failed("CHECKSUMS");
        assert!(
            ran.stderr.contains("damaged: B/BO/BOB/sub/CHECKSUMS\n"),
            "{}",
            ran.show()
        );
        assert_eq!(std::fs::read(&sums).unwrap(), bad, "{how}");

        // On some file systems, both could have the same time.
        let state = std::fs::read(fixture.mirror.join(".upt-minicpan/state.json")).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&state).unwrap();
        let known = &state["checksums"]["B/BO/BOB/sub/CHECKSUMS"]["modified"];
        let known = std::time::Duration::from_nanos(known.as_u64().unwrap());
        let open = std::fs::File::options().write(true).open(&sums).unwrap();
        // If it is marked, not every file system can have a file from then. That is fine too.
        let _ = open.set_modified(std::time::UNIX_EPOCH + known);
        drop(open);

        if how == "download" {
            write(&fixture.upstream.join(ACME), &acme);
        } else {
            std::fs::remove_dir_all(fixture.mirror.join(ACME)).unwrap();
        }
        fixture.update().counts(0, 3, 0);
        assert_eq!(std::fs::read(&sums).unwrap(), good, "{how}");
        fixture.has(&[ONE, TWO, ZIP]);

        // After that, what is known is about the new ones.
        let bad = corrupt_at(&sums, signature);
        fixture.update().counts(0, 3, 0);
        assert_eq!(std::fs::read(&sums).unwrap(), bad, "{how}");
    }
}

#[test]
fn verify_needs_an_update() {
    let fixture = Fixture::usual("verify-prune");
    fixture.update().counts(3, 0, 0);
    let ran = fixture.minicpan(&["--verify", "--prune-only"]);
    assert_eq!(ran.code, Some(2), "{}", ran.show());
    assert!(ran.stderr.contains("--prune-only"), "{}", ran.show());
    // The others are only about what comes after that.
    fixture.index(&[("One", ONE), ("Zip", ZIP)]);
    corrupt(&fixture.in_mirror(ONE));
    let ran = fixture.update_with(&["--verify", "--prune-dry-run"]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let line = format!("would prune: authors/id/{TWO}\n");
    assert!(ran.stdout.contains(&line), "{}", ran.show());
    assert_eq!(std::fs::read(fixture.in_mirror(ONE)).unwrap(), gz(ONE));
    fixture.has(&[ONE, TWO, ZIP]);
}

#[test]
fn a_failed_update_leaves_the_old_mirror() {
    let fixture = Fixture::usual("failed");
    fixture.update().counts(3, 0, 0);
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();

    // One archive is new, one is missing, and the others are obsolete.
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.index(&[("Two", TWO_NEW), ("New", new)]);
    let unchanged = || {
        assert_eq!(std::fs::read(fixture.mirror.join(INDEX)).unwrap(), index);
        fixture.has_archives(&[ONE, TWO, ZIP, new]);
    };
    fixture.update().failed(TWO_NEW);
    unchanged();

    // Nor is what is no archive, or not all of one, good enough.
    let upstream = fixture.upstream.join("authors/id").join(TWO_NEW);
    let whole = gz(TWO_NEW);
    for bad in [&b"<html>Sorry</html>"[..], &whole[..whole.len() - 1]] {
        std::fs::write(&upstream, bad).unwrap();
        fixture.update().failed(TWO_NEW);
        unchanged();
    }

    // The next one goes on from there. It also remembers what it got in vain.
    let other = "D/DA/DAVE/Other-1.00.tar.gz";
    fixture.archive(other);
    fixture.index(&[("Two", TWO), ("Other", other)]);
    fixture.update().counts(1, 1, 3);
    fixture.has(&[TWO, other]);
}

#[test]
fn an_unusable_index_changes_nothing() {
    let fixture = Fixture::usual("index");
    fixture.update().counts(3, 0, 0);
    let before = files(&fixture.mirror);
    let whole = std::fs::read(fixture.upstream.join(INDEX)).unwrap();
    let index = |bytes: &[u8]| std::fs::write(fixture.upstream.join(INDEX), bytes).unwrap();

    index(&whole[..whole.len() - 1]);
    fixture.update().failed("package index");
    fixture.index(&[]);
    fixture.update().failed("no packages");
    fixture.index(&[("One", "../../../escaped.tar.gz")]);
    fixture.update().failed("unsafe path");
    std::fs::remove_file(fixture.upstream.join(INDEX)).unwrap();
    fixture.update().failed("package index");

    let mut after = files(&fixture.mirror);
    after.retain(|path| !path.starts_with(".upt-minicpan/staging/"));
    assert_eq!(after, before);
    index(&whole);
    fixture.update().counts(0, 3, 0);
}

#[test]
fn pruning_that_failed_is_tried_again() {
    let fixture = Fixture::usual("prune");
    fixture.update().counts(3, 0, 0);
    fixture.index(&[("One", ONE)]);

    // A directory in place of the file is something that cannot be removed.
    let two = fixture.in_mirror(TWO);
    std::fs::remove_file(&two).unwrap();
    write(&two.join("x"), b"");
    let ran = fixture.update();
    ran.failed("1 obsolete files could not be removed");
    ran.failed(TWO);
    // The mirror itself is up to date.
    fixture.has(&[ONE, &format!("{TWO}/x")]);

    // The index is still the same.
    std::fs::remove_dir_all(&two).unwrap();
    std::fs::write(&two, gz(TWO)).unwrap();
    fixture.update().counts(0, 1, 1);
    fixture.has(&[ONE]);
    fixture.update().counts(0, 1, 0);
}

impl Ran {
    /// Assert that the command succeeded, with exactly these lines after the ones
    /// about the mirror and the upstream.
    fn lines(&self, expected: &[&str]) {
        assert_eq!(self.code, Some(0), "{}", self.show());
        let about = |line: &&str| line.starts_with("mirror: ") || line.starts_with("upstream: ");
        let lines: Vec<&str> = self.stdout.lines().skip_while(about).collect();
        assert_eq!(lines, expected, "{}", self.show());
    }
}

/// A mirror for which `TWO` and `ZIP` are obsolete according to its own index, as
/// the update to that was only a dry run for pruning.
fn unpruned(tag: &str) -> Fixture {
    let fixture = Fixture::usual(tag);
    fixture.update().counts(3, 0, 0);
    fixture.index(&[("One", ONE)]);
    let ran = fixture.update_with(&["--prune-dry-run"]);
    let two = format!("would prune: authors/id/{TWO}");
    let zip = format!("would prune: authors/id/{ZIP}");
    ran.lines(&[
        &two,
        &zip,
        &format!("would prune: {ZIP_SUMS}"),
        "archives: 1 (0 downloaded, 0 B; 1 reused; 2 to prune)",
        "checksums: 1 (0 downloaded, 0 B; 1 reused; 1 to prune)",
    ]);
    // The rest of the update was real.
    fixture.has(&[ONE, TWO, ZIP]);
    fixture
}

#[test]
fn prune_only_goes_by_the_index_in_the_mirror() {
    let fixture = unpruned("only");
    // Of no concern to this, and there is nothing to get it from either.
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();
    std::fs::remove_dir_all(&fixture.upstream).unwrap();
    let own = "A/AC/ACME/Own-1.00.tar.gz";
    write(&fixture.in_mirror(own), b"mine");

    // With both, nothing at all is written.
    let state = || std::fs::read(fixture.mirror.join(".upt-minicpan/state.json")).unwrap();
    let before = (files(&fixture.mirror), state());
    let two = format!("would prune: authors/id/{TWO}");
    let zip = format!("would prune: authors/id/{ZIP}");
    for _ in 0..2 {
        let ran = fixture.minicpan(&["--prune-only", "--prune-dry-run"]);
        ran.lines(&[
            &two,
            &zip,
            &format!("would prune: {ZIP_SUMS}"),
            "archives: 1 (2 to prune)",
            "checksums: 1 to prune",
        ]);
        assert!((files(&fixture.mirror), state()) == before);
    }

    let ran = fixture.minicpan(&["--prune-only"]);
    ran.lines(&["archives: 1 (2 pruned)", "checksums: 1 pruned"]);
    fixture.has_archives(&[ONE, own]);
    assert!(std::fs::read(fixture.mirror.join(INDEX)).unwrap() == index);
    let ran = fixture.minicpan(&["--prune-only"]);
    ran.lines(&["archives: 1 (0 pruned)", "checksums: 0 pruned"]);
}

#[test]
fn prune_only_takes_a_mirror() {
    let fixture = Fixture::usual("none");
    std::fs::create_dir_all(&fixture.mirror).unwrap();
    std::fs::write(fixture.mirror.join("mine"), "").unwrap();
    for args in [
        &["--prune-only"][..],
        &["--prune-only", "--prune-dry-run"],
        &["--prune-only", "--prune-untracked"],
    ] {
        fixture.minicpan(args).failed("mirror");
        assert_eq!(files(&fixture.mirror), BTreeSet::from(["mine".to_string()]));
        assert!(!fixture.mirror.join(".upt-minicpan").exists());
    }
    let ran = fixture.update_with(&["--prune-only"]);
    assert_eq!(ran.code, Some(2), "{}", ran.show());
}

#[test]
fn prune_untracked_removes_what_is_not_part_of_the_mirror() {
    let fixture = unpruned("all");
    let old = "authors/id/A/AC/ACME/Old-1.00.tar.gz";
    for path in ["authors/01mailrc.txt.gz", old, "modules/x/y"] {
        write(&fixture.mirror.join(path), b"mine");
    }
    std::fs::create_dir(fixture.mirror.join("authors/empty")).unwrap();
    // The rest is of no concern to it.
    let rest = ["RECENT", "x/authors/y", "authors.txt"];
    for path in rest {
        write(&fixture.mirror.join(path), b"mine");
    }
    let before = files(&fixture.mirror);

    // This is not --prune-only: there is an update to a release that is new.
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.index(&[("One", ONE), ("New", new)]);
    let ran = fixture.update_with(&["--prune-untracked", "--prune-dry-run"]);
    let two = format!("would prune: authors/id/{TWO}");
    let zip = format!("would prune: authors/id/{ZIP}");
    let size = gz(new).len();
    let sums = std::fs::read(fixture.in_mirror("C/CA/CAROL/CHECKSUMS")).unwrap();
    let sums = sums.len();
    ran.lines(&[
        &two,
        &zip,
        &format!("would prune: {ZIP_SUMS}"),
        "would prune: authors/01mailrc.txt.gz",
        "would prune: authors/empty/",
        &format!("would prune: {old}"),
        "would prune: modules/x/y",
        "would prune: modules/x/",
        &format!("archives: 2 (1 downloaded, {size} B; 1 reused; 2 to prune)"),
        &format!("checksums: 2 (1 downloaded, {sums} B; 1 reused; 1 to prune)"),
        "untracked: 3 to prune",
    ]);
    let mut expected = before;
    expected.insert(format!("authors/id/{new}"));
    expected.insert("authors/id/C/CA/CAROL/CHECKSUMS".to_string());
    assert_eq!(files(&fixture.mirror), expected);

    let ran = fixture.update_with(&["--prune-untracked"]);
    ran.lines(&[
        "archives: 2 (0 downloaded, 0 B; 2 reused; 2 pruned)",
        "checksums: 2 (0 downloaded, 0 B; 2 reused; 1 pruned)",
        "untracked: 3 pruned",
    ]);
    fixture.has(&[ONE, new]);
    let expected = [
        ".upt-minicpan/lock",
        ".upt-minicpan/state.json",
        &format!("authors/id/{ONE}"),
        &format!("authors/id/{new}"),
        "authors/id/A/AC/ACME/CHECKSUMS",
        "authors/id/C/CA/CAROL/CHECKSUMS",
        INDEX,
    ];
    let expected = expected.iter().chain(&rest).map(|path| path.to_string());
    assert_eq!(files(&fixture.mirror), expected.collect());
    assert!(!fixture.mirror.join("modules/x").exists());
    assert!(!fixture.mirror.join("authors/empty").exists());

    write(&fixture.mirror.join("modules/06perms.txt"), b"mine");
    let ran = fixture.minicpan(&["--prune-only", "--prune-untracked"]);
    ran.lines(&[
        "archives: 2 (0 pruned)",
        "checksums: 0 pruned",
        "untracked: 1 pruned",
    ]);
    fixture.update().counts(0, 2, 0);
}

/// Without a list of what `upt` put there, everything the index has is kept.
#[test]
fn prune_untracked_for_a_mirror_from_another_tool() {
    let mut fixture = Fixture::usual("other");
    fixture.mirror = fixture.upstream.clone();
    let ran = fixture.minicpan(&["--prune-only"]);
    ran.lines(&["archives: 3 (0 pruned)", "checksums: 0 pruned"]);
    let ran = fixture.minicpan(&["--prune-only", "--prune-untracked"]);
    ran.lines(&[
        "archives: 3 (0 pruned)",
        "checksums: 0 pruned",
        "untracked: 1 pruned",
    ]);
    fixture.has(&[ONE, TWO, ZIP]);
}

#[test]
fn nothing_is_pruned_if_the_update_fails() {
    let fixture = unpruned("unfinished");
    let other = fixture.mirror.join("modules/06perms.txt");
    write(&other, b"mine");
    fixture.index(&[("One", ONE), ("Two", TWO_NEW)]);
    fixture.update_with(&["--prune-untracked"]).failed(TWO_NEW);
    fixture.has_archives(&[ONE, TWO, ZIP]);
    assert!(other.exists());
}

#[test]
fn prune_untracked_refuses_to_remove_the_upstream() {
    let mut fixture = Fixture::usual("inside");
    fixture.update().counts(3, 0, 0);
    let inside = fixture.mirror.join("modules/upstream");
    std::fs::rename(&fixture.upstream, &inside).unwrap();
    fixture.upstream = inside;
    let ran = fixture.update_with(&["--prune-untracked"]);
    ran.failed("the upstream is in the mirror's `modules`");
    assert!(fixture.upstream.join(INDEX).exists());
}

#[cfg(unix)]
#[test]
fn prune_untracked_does_not_follow_symbolic_links() {
    let fixture = Fixture::usual("links");
    // One that is needed, and one that is not.
    let archives = fixture.tmp.0.join("elsewhere");
    let other = fixture.tmp.0.join("other");
    write(&archives.join("mine"), b"mine");
    write(&other.join("mine"), b"mine");
    std::fs::create_dir_all(fixture.mirror.join("authors")).unwrap();
    let link = |to: &Path, at: &str| {
        std::os::unix::fs::symlink(to, fixture.mirror.join(at)).unwrap();
    };
    link(&archives, "authors/id");
    fixture.update().counts(3, 0, 0);
    link(&other, "modules/other");
    let ran = fixture.update_with(&["--prune-untracked"]);
    ran.lines(&[
        "archives: 3 (0 downloaded, 0 B; 3 reused; 0 pruned)",
        "checksums: 2 (0 downloaded, 0 B; 2 reused; 0 pruned)",
        "untracked: 1 pruned",
    ]);
    fixture.has(&[ONE, TWO, ZIP, "mine"]);
    assert!(!fixture.mirror.join("modules/other").is_symlink());
    assert!(other.join("mine").exists());
}

/// What is there is not the mirror's, even if it has the same name.
#[cfg(unix)]
#[test]
fn pruning_does_not_follow_a_link_in_place_of_a_directory() {
    let fixture = Fixture::usual("replaced");
    fixture.update().counts(3, 0, 0);
    let elsewhere = fixture.tmp.0.join("elsewhere");
    let external = elsewhere.join("BOB/sub/Zip-1.00.zip");
    write(&external, b"mine");
    let parent = fixture.mirror.join("authors/id/B/BO");
    std::fs::remove_dir_all(&parent).unwrap();
    std::fs::write(elsewhere.join("BOB/sub/CHECKSUMS"), "mine").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &parent).unwrap();

    // The other obsolete archive is still removed, once.
    fixture.index(&[("One", ONE)]);
    for args in [
        &["--mirror-base-url", &file_url(&fixture.upstream)][..],
        &["--prune-only"],
        &["--prune-only", "--prune-dry-run"],
        &["--prune-only", "--prune-untracked"],
    ] {
        let ran = fixture.minicpan(args);
        ran.failed("2 obsolete files could not be removed");
        ran.failed("B/BO is a symbolic link");
        assert!(elsewhere.join("BOB/sub/CHECKSUMS").exists());
        assert_eq!(std::fs::read(&external).unwrap(), b"mine");
        assert!(parent.is_symlink());
        assert!(!fixture.in_mirror(TWO).exists());
    }

    // It was not forgotten.
    std::fs::remove_file(&parent).unwrap();
    write(&fixture.in_mirror(ZIP), b"PK");
    let ran = fixture.minicpan(&["--prune-only"]);
    ran.lines(&["archives: 1 (1 pruned)", "checksums: 0 pruned"]);
    fixture.has(&[ONE]);
}

const ACME: &str = "A/AC/ACME";

/// What the upstream has, signed or not, with entries for what the mirror does not have.
#[test]
fn checksums_are_those_of_the_upstream() {
    let fixture = Fixture::usual("sums");
    let local = "L/LO/LOCAL/Mine-1.00.tar.gz";
    fixture.archive(local);
    fixture.index(&[("One", ONE), ("Two", TWO), ("Zip", ZIP), ("Mine", local)]);
    let ran = fixture.update();
    ran.counts(4, 0, 0);
    // Two of the archives share one.
    assert!(ran.stdout.contains("\nchecksums: 3 (3 downloaded, "));
    let dirs = [ACME, "B/BO/BOB/sub", "L/LO/LOCAL"];
    assert_eq!(fixture.sums(), dirs);
    dirs.iter().for_each(|dir| fixture.same_sums(dir));
    let read = |dir| std::fs::read_to_string(fixture.in_mirror(dir).join("CHECKSUMS")).unwrap();
    assert!(read(ACME).contains("-----BEGIN PGP SIGNATURE-----"));
    assert!(read(ACME).contains("One-0.99.tar.gz"));
    assert!(!read("L/LO/LOCAL").contains("PGP"));
}

/// A later one is only of use if it has something that this one does not.
#[test]
fn checksums_are_refreshed_when_archives_need_it() {
    let fixture = Fixture::usual("refresh");
    fixture.update().counts(3, 0, 0);
    let upstream = |dir: &str| {
        fixture
            .upstream
            .join("authors/id")
            .join(dir)
            .join("CHECKSUMS")
    };
    let before = std::fs::read(fixture.in_mirror(ACME).join("CHECKSUMS")).unwrap();
    // Not even looked at.
    std::fs::remove_file(upstream("B/BO/BOB/sub")).unwrap();
    fixture.archive("A/AC/ACME/Unrelated-1.00.tar.gz");
    fixture.checksums();
    std::fs::remove_file(upstream("B/BO/BOB/sub")).unwrap();
    let ran = fixture.update();
    ran.counts(0, 3, 0);
    assert!(ran.stdout.contains("\nchecksums: 2 (0 downloaded, "));
    let after = std::fs::read(fixture.in_mirror(ACME).join("CHECKSUMS")).unwrap();
    assert!(after == before);

    // A new archive in the same directory.
    fixture.archive(TWO_NEW);
    fixture.index(&[("One", ONE), ("Two", TWO_NEW), ("Zip", ZIP)]);
    let ran = fixture.update();
    ran.counts(1, 2, 1);
    assert!(ran.stdout.contains("\nchecksums: 2 (1 downloaded, "));
    fixture.same_sums(ACME);

    // Those that are missing, damaged or changed.
    let sums = fixture.in_mirror(ACME).join("CHECKSUMS");
    let changed = std::fs::read_to_string(&sums).unwrap() + "\n";
    for bad in [None, Some(""), Some("<html>Sorry</html>"), Some(&changed)] {
        std::fs::remove_file(&sums).unwrap();
        if let Some(bad) = bad {
            std::fs::write(&sums, bad).unwrap();
        }
        fixture.update().counts(0, 3, 0);
        fixture.same_sums(ACME);
    }
}

/// The mirror can still be used with those it had, and nothing is pruned.
#[test]
fn an_update_without_all_checksums_fails() {
    let fixture = Fixture::usual("no-sums");
    fixture.update().counts(3, 0, 0);
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();
    let sums = std::fs::read(fixture.in_mirror(ACME).join("CHECKSUMS")).unwrap();

    // Those for `ACME` no longer have `TWO`, which the old index refers to, and there is
    // something wrong with the others.
    let new = "C/CA/CAROL/New-1.00.tar.gz";
    fixture.archive(new);
    fixture.archive(TWO_NEW);
    std::fs::remove_file(fixture.upstream.join("authors/id").join(TWO)).unwrap();
    fixture.index(&[("One", ONE), ("Two", TWO_NEW), ("New", new)]);
    let carol = fixture.upstream.join("authors/id/C/CA/CAROL/CHECKSUMS");
    let whole = std::fs::read_to_string(&carol).unwrap();
    let start = &whole[..whole.len() / 2];
    for bad in [None, Some("<html>Sorry</html>"), Some(start)] {
        std::fs::remove_file(&carol).unwrap();
        if let Some(bad) = bad {
            std::fs::write(&carol, bad).unwrap();
        }
        let ran = fixture.update_with(&["--prune-untracked"]);
        ran.failed("C/CA/CAROL/CHECKSUMS");
        ran.failed("1 of 2 checksums are missing or damaged, so the index was not updated");
        assert_eq!(std::fs::read(fixture.mirror.join(INDEX)).unwrap(), index);
        let found = std::fs::read(fixture.in_mirror(ACME).join("CHECKSUMS")).unwrap();
        assert!(found == sums, "replaced");
        fixture.has_archives(&[ONE, TWO, TWO_NEW, ZIP, new]);
        std::fs::write(&carol, "").unwrap();
    }

    std::fs::write(&carol, &whole).unwrap();
    fixture.update().counts(0, 3, 2);
    fixture.has(&[ONE, TWO_NEW, new]);
    assert_eq!(fixture.sums(), [ACME, "C/CA/CAROL"]);
    fixture.same_sums(ACME);
}

/// Not even if only one of them cannot be.
#[test]
fn checksums_and_the_index_are_replaced_together() {
    let fixture = Fixture::usual("together");
    fixture.update().counts(3, 0, 0);
    let index = std::fs::read(fixture.mirror.join(INDEX)).unwrap();
    let sums = std::fs::read(fixture.in_mirror(ACME).join("CHECKSUMS")).unwrap();
    let zip = "B/BO/BOB/sub/Zip-1.01.zip";
    write(
        &fixture.upstream.join("authors/id").join(zip),
        b"PK\x03\x04 1.01 PK\x05\x06",
    );
    fixture.archive(TWO_NEW);
    fixture.index(&[("One", ONE), ("Two", TWO_NEW), ("Zip", zip)]);

    let blocked = fixture.mirror.join(ZIP_SUMS);
    std::fs::remove_file(&blocked).unwrap();
    write(&blocked.join("x"), b"mine");
    fixture.update().failed("CHECKSUMS");
    let unchanged = || {
        assert_eq!(std::fs::read(fixture.mirror.join(INDEX)).unwrap(), index);
        let found = std::fs::read(fixture.in_mirror(ACME).join("CHECKSUMS")).unwrap();
        assert!(found == sums, "replaced");
    };
    unchanged();
    std::fs::remove_dir_all(&blocked).unwrap();

    // As if a run had ended after it replaced both, but before it was done.
    let work = fixture.mirror.join(".upt-minicpan/publishing");
    let acme = format!("authors/id/{ACME}/CHECKSUMS");
    let interrupt = || {
        write(&work.join("old-0"), &sums);
        write(&work.join("old-1"), &index);
        let journal = format!(
            r#"{{"files":[{{"path":"{acme}","existed":true}},{{"path":"{INDEX}","existed":true}}]}}"#
        );
        write(&work.join("journal.json"), journal.as_bytes());
        for path in [acme.as_str(), INDEX] {
            std::fs::copy(fixture.upstream.join(path), fixture.mirror.join(path)).unwrap();
        }
    };
    interrupt();
    // A dry run goes by the old index, but leaves putting that back to others.
    let before = files(&fixture.mirror);
    let ran = fixture.minicpan(&["--prune-only", "--prune-dry-run"]);
    ran.lines(&[
        &format!("would prune: authors/id/{TWO_NEW}"),
        &format!("would prune: authors/id/{zip}"),
        "archives: 3 (2 to prune)",
        "checksums: 0 to prune",
    ]);
    assert_eq!(files(&fixture.mirror), before);
    let ran = fixture.minicpan(&["--prune-only"]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.stderr.contains("interrupted"), "{}", ran.show());
    unchanged();
    assert!(!work.exists());
    fixture.has_archives(&[ONE, TWO, ZIP]);

    interrupt();
    let ran = fixture.update();
    ran.counts(2, 1, 2);
    assert!(ran.stderr.contains("interrupted"), "{}", ran.show());
    fixture.has(&[ONE, TWO_NEW, zip]);
    fixture.same_sums(ACME);
    fixture.same_sums("B/BO/BOB/sub");
    assert!(!work.exists());
}

/// Such as when an archive was replaced by another of the same name.
#[test]
fn archives_that_the_checksums_do_not_have() {
    let fixture = Fixture::usual("unlisted");
    let acme = fixture.upstream.join("authors/id/A/AC/ACME/CHECKSUMS");
    let text = checksums(&[("One-1.00.tar.gz", b"another")], true);
    std::fs::write(&acme, text).unwrap();
    // It is not for `upt` to say which one is right.
    for _ in 0..2 {
        let ran = fixture.update();
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        let warning = "warning: 2 archives do not have the right checksum upstream, such as \
                       One-1.00.tar.gz in A/AC/ACME/CHECKSUMS";
        assert!(ran.stderr.contains(warning), "{}", ran.show());
        fixture.has(&[ONE, TWO, ZIP]);
        fixture.same_sums(ACME);
    }
    fixture.checksums();
    let ran = fixture.update();
    assert!(!ran.stderr.contains("warning"), "{}", ran.show());
    fixture.same_sums(ACME);
}

#[test]
fn checksums_are_pruned_with_the_last_archive_of_their_directory() {
    let fixture = Fixture::usual("prune-sums");
    fixture.update().counts(3, 0, 0);
    // These are not the mirror's, and there is one in a directory that is.
    for path in ["B/BO/BOB/sub/mine", "D/DA/DAVE/CHECKSUMS"] {
        write(&fixture.in_mirror(path), b"mine");
    }

    // One of two is not the last.
    fixture.index(&[("One", ONE), ("Zip", ZIP)]);
    fixture.update().counts(0, 2, 1);
    let dirs = [ACME, "B/BO/BOB/sub", "D/DA/DAVE"];
    assert_eq!(fixture.sums(), dirs);

    fixture.index(&[("One", ONE)]);
    let ran = fixture.update();
    ran.counts(0, 1, 1);
    assert!(ran.stdout.contains("; 1 reused; 1 pruned)\nchecksums: 1 ("));
    assert_eq!(fixture.sums(), [ACME, "D/DA/DAVE"]);
    fixture.has(&[ONE, "B/BO/BOB/sub/mine"]);

    let ran = fixture.update_with(&["--prune-untracked"]);
    assert!(ran.stdout.contains("untracked: 2 pruned"), "{}", ran.show());
    assert_eq!(fixture.sums(), [ACME]);
}

/// One that an `upt` made that did not have `CHECKSUMS` yet.
#[test]
fn a_mirror_without_checksums_gets_them() {
    let fixture = Fixture::usual("migrate");
    fixture.update().counts(3, 0, 0);
    let state_path = fixture.mirror.join(".upt-minicpan/state.json");
    let state = std::fs::read(&state_path).unwrap();
    let mut state: serde_json::Value = serde_json::from_slice(&state).unwrap();
    state["version"] = 1.into();
    state.as_object_mut().unwrap().remove("checksums").unwrap();
    let old = state.to_string();
    let downgrade = || {
        std::fs::write(&state_path, &old).unwrap();
        for dir in fixture.sums() {
            std::fs::remove_file(fixture.in_mirror(&dir).join("CHECKSUMS")).unwrap();
        }
    };

    // Pruning alone does not get them.
    downgrade();
    let ran = fixture.minicpan(&["--prune-only"]);
    ran.lines(&["archives: 3 (0 pruned)", "checksums: 0 pruned"]);
    assert!(fixture.sums().is_empty());

    downgrade();
    // Not all are there at first. The ones that are need not be downloaded again.
    let bob = fixture.upstream.join(ZIP_SUMS);
    let sums = std::fs::read(&bob).unwrap();
    std::fs::remove_file(&bob).unwrap();
    fixture
        .update()
        .failed("1 of 2 checksums are missing or damaged");
    std::fs::write(&bob, sums).unwrap();
    let ran = fixture.update();
    ran.counts(0, 3, 0);
    assert!(ran.stdout.contains("\nchecksums: 2 (1 downloaded, "));
    fixture.has(&[ONE, TWO, ZIP]);
    fixture.same_sums(ACME);
    fixture.same_sums("B/BO/BOB/sub");
}

#[test]
fn one_update_at_a_time() {
    let fixture = Fixture::usual("lock");
    fixture.update().counts(3, 0, 0);
    let path = fixture.mirror.join(".upt-minicpan/lock");
    let lock = std::fs::File::open(path).unwrap();
    lock.lock().unwrap();
    fixture.update().failed("already being updated");
    for args in [&["--prune-only"][..], &["--prune-only", "--prune-dry-run"]] {
        fixture.minicpan(args).failed("already being updated");
    }
    drop(lock);
    fixture.update().counts(0, 3, 0);
}

#[test]
fn does_not_update_from_itself() {
    let fixture = Fixture::usual("itself");
    fixture.update().counts(3, 0, 0);
    for upstream in [
        file_url(&fixture.mirror),
        fixture.mirror.display().to_string(),
    ] {
        fixture.update_from(&upstream).failed("its own upstream");
    }
    fixture.has(&[ONE, TWO, ZIP]);
}

/// The configured mirror, a local path or URL as the override, and HTTP.
#[test]
fn upstream_selection() {
    let fixture = Fixture::usual("upstream");
    let mut cmd = fixture.upt();
    cmd.args(["minicpan", "--directory"]).arg(&fixture.mirror);
    Ran::new(&mut cmd).failed("http://127.0.0.1:1");

    // Not affected by where `upt cpan` gets releases from.
    let config = format!(
        "[cpan]\nsource = \"metacpan\"\nmirror-base-url = {:?}\n",
        file_url(&fixture.upstream)
    );
    std::fs::write(fixture.tmp.0.join("config.toml"), config).unwrap();
    Ran::new(&mut cmd).counts(3, 0, 0);

    std::fs::remove_dir_all(&fixture.mirror).unwrap();
    let path = fixture.upstream.display().to_string();
    fixture.update_from(&path).counts(3, 0, 0);

    std::fs::remove_dir_all(&fixture.mirror).unwrap();
    let base = serve(fixture.upstream.clone(), None);
    fixture.update_from(&base).counts(3, 0, 0);
    fixture.has(&[ONE, TWO, ZIP]);
    std::fs::remove_file(fixture.upstream.join("authors/id").join(TWO)).unwrap();
    fixture.update_from(&base).counts(0, 3, 0);
    std::fs::remove_file(fixture.in_mirror(TWO)).unwrap();
    fixture.update_from(&base).failed("HTTP 404");
}

#[cfg(unix)]
#[test]
fn the_default_directory_is_in_the_home_directory() {
    let mut fixture = Fixture::usual("default");
    let mut cmd = fixture.upt();
    cmd.args(["minicpan", "--mirror-base-url"]);
    Ran::new(cmd.arg(file_url(&fixture.upstream))).counts(3, 0, 0);
    fixture.mirror = fixture.tmp.0.join("home/minicpan");
    fixture.has(&[ONE, TWO, ZIP]);
}

#[test]
fn archives_with_a_plus_in_their_path() {
    let fixture = Fixture::new("plus");
    let plus = "A/AC/ACME/c++/Tabs+Wrap-1.00.tar.gz";
    fixture.archive(plus);
    fixture.index(&[("Tabs", plus)]);
    let base = serve(fixture.upstream.clone(), None);
    fixture.update_from(&base).counts(1, 0, 0);
    fixture.has(&[plus]);
    std::fs::remove_dir_all(&fixture.mirror).unwrap();
    fixture.update().counts(1, 0, 0);
    fixture.has(&[plus]);
}

/// Serve the files in `dir` over HTTP, but never answer for the archive `hang`.
/// Returns the base URL.
fn serve(dir: PathBuf, hang: Option<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let dir = dir.clone();
            std::thread::spawn(move || answer(stream, &dir, hang));
        }
    });
    base
}

fn answer(mut stream: TcpStream, dir: &Path, hang: Option<&str>) {
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let request = lines
        .next()
        .unwrap_or(Ok(String::new()))
        .unwrap_or_default();
    while lines
        .next()
        .is_some_and(|line| line.is_ok_and(|l| !l.is_empty()))
    {}
    let path = request.split(' ').nth(1).unwrap_or("/");
    if hang.is_some_and(|hang| path.ends_with(hang)) {
        // Until the client is gone.
        lines.for_each(drop);
        return;
    }
    let file = dir.join(path.trim_start_matches('/').replace("%2B", "+"));
    let (status, body) = match std::fs::read(file) {
        // Like cpan.metacpan.org has it.
        _ if path.contains('+') => ("403 Forbidden", Vec::new()),
        Ok(body) => ("200 OK", body),
        Err(_) => ("404 Not Found", Vec::new()),
    };
    let length = body.len();
    let head =
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

fn tool_available(bin: &str) -> bool {
    let out = Command::new(bin).arg("--version").output();
    out.is_ok_and(|out| out.status.success())
}

/// Give the upstream a release of `Acme-Mini-<leaf>` that can be installed.
fn release(fixture: &Fixture, leaf: &str, prereqs: &[&str]) -> (String, String) {
    let name = format!("Acme-Mini-{leaf}-1.00");
    let src = fixture.tmp.0.join("src");
    let module = format!("Acme::Mini::{leaf}");
    let requires: Vec<String> = prereqs.iter().map(|m| format!("\"{m}\":\"0\"")).collect();
    let requires = requires.join(",");
    let perl = requires.replace(':', "=>").replace("=>=>", "::");
    for (file, content) in [
        (
            "Makefile.PL".to_string(),
            format!(
                "use ExtUtils::MakeMaker;\n\
                 WriteMakefile(NAME => '{module}', VERSION => '1.00', PREREQ_PM => {{{perl}}});\n"
            ),
        ),
        (
            "META.json".to_string(),
            format!(
                "{{\"name\":\"Acme-Mini-{leaf}\",\"version\":\"1.00\",\"dynamic_config\":0,\
                 \"abstract\":\"x\",\"author\":[\"x\"],\"license\":[\"perl_5\"],\
                 \"generated_by\":\"x\",\"release_status\":\"stable\",\
                 \"meta-spec\":{{\"version\":2}},\"prereqs\":{{\
                 \"configure\":{{\"requires\":{{\"ExtUtils::MakeMaker\":\"0\"}}}},\
                 \"runtime\":{{\"requires\":{{{requires}}}}}}}}}"
            ),
        ),
        (
            format!("lib/Acme/Mini/{leaf}.pm"),
            format!("package {module};\nour $VERSION = '1.00';\n1;\n"),
        ),
        (
            "t/load.t".to_string(),
            format!("use Test::More tests => 1;\nuse_ok('{module}');\n"),
        ),
    ] {
        write(&src.join(&name).join(file), content.as_bytes());
    }
    let path = format!("A/AC/ACME/{name}.tar.gz");
    let archive = fixture.upstream.join("authors/id").join(&path);
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    let mut tar = Command::new("tar");
    tar.arg("-czf").arg(&archive).arg("-C").arg(&src).arg(&name);
    let ran = Ran::new(&mut tar);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    (module, path)
}

/// Both clients get by with what the mirror has, and nothing else.
#[test]
fn clients_can_install_from_the_mirror_alone() {
    let required = std::env::var_os("UPT_TEST_REQUIRE_CPANM").is_some();
    if ["perl", "make", "tar"].iter().any(|t| !tool_available(t)) {
        assert!(!required, "`perl`, `make` or `tar` not on PATH");
        eprintln!("skipping: `perl`, `make` or `tar` not on PATH");
        return;
    }
    let fixture = Fixture::new("install");
    let releases = [
        release(&fixture, "Top", &["Acme::Mini::Middle"]),
        release(&fixture, "Middle", &["Acme::Mini::Base"]),
        release(&fixture, "Base", &[]),
    ];
    let packages: Vec<(&str, &str)> = releases
        .iter()
        .map(|(module, path)| (module.as_str(), path.as_str()))
        .collect();
    fixture.index(&packages);
    fixture.update().counts(3, 0, 0);
    std::fs::remove_dir_all(&fixture.upstream).unwrap();
    let mirror = file_url(&fixture.mirror);
    let installed = |base: &Path, ran: &Ran| {
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        for leaf in ["Top", "Middle", "Base"] {
            let module = base.join(format!("lib/perl5/Acme/Mini/{leaf}.pm"));
            assert!(module.is_file(), "{leaf}: {}", ran.show());
        }
    };

    let base = fixture.tmp.0.join("by-upt");
    let config = format!(
        "[cpan]\nsource = \"mirror\"\nmirror-base-url = {mirror:?}\n\
         metacpan-base-url = \"http://127.0.0.1:1/\"\n\
         [perl]\ndefault = \"itest\"\n\
         [perl.itest]\nperl = \"perl\"\ninstall-base = {base:?}\nlib = [{:?}]\n",
        base.join("lib/perl5")
    );
    std::fs::write(fixture.tmp.0.join("config.toml"), config).unwrap();
    let mut cmd = fixture.upt();
    let ran = Ran::new(cmd.args(["cpan", "install", "Acme::Mini::Top"]));
    installed(&base, &ran);

    if !tool_available("cpanm") {
        assert!(!required, "cpanm not on PATH");
        eprintln!("skipping the part about cpanm: not on PATH");
        return;
    }
    // Without these two, `cpanm --verify` has a warning, and does not verify anything.
    // They are for signatures in distributions, which these do not have, so it is enough
    // if they are there.
    let stub = fixture.tmp.0.join("stub");
    if !required {
        write(
            &stub.join("Module/Signature.pm"),
            b"package Module::Signature; 1;\n",
        );
        write(&stub.join("cpansign"), b"#!/bin/sh\nexit 1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(stub.join("cpansign"), mode).unwrap();
        }
    }
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::split_paths(&path).chain([stub.clone()]);
    let path = std::env::join_paths(path).unwrap();
    let cpanm = |tag: &str, args: &[&str]| {
        let base = fixture.tmp.0.join(tag);
        let mut cmd = Command::new("cpanm");
        fixture.offline(&mut cmd);
        cmd.env("PATH", &path).env("PERL5LIB", &stub);
        // Not to have what an earlier one downloaded.
        cmd.env("PERL_CPANM_HOME", fixture.tmp.0.join(format!("{tag}-home")));
        cmd.args(["--mirror", &mirror, "--mirror-only", "--local-lib"]);
        let ran = Ran::new(cmd.arg(&base).args(args).arg("Acme::Mini::Top"));
        (base, ran)
    };
    let (base, ran) = cpanm("by-cpanm", &[]);
    installed(&base, &ran);

    let (base, ran) = cpanm("verified", &["--verify", "--verbose"]);
    installed(&base, &ran);
    for leaf in ["Top", "Middle", "Base"] {
        let line = format!("Checksum for Acme-Mini-{leaf}-1.00.tar.gz: Verified!");
        let said = ran.stdout.contains(&line) || ran.stderr.contains(&line);
        assert!(said, "{line}: {}", ran.show());
    }

    // It really is these `CHECKSUMS` that it goes by.
    let sums = fixture.in_mirror("A/AC/ACME/CHECKSUMS");
    let bad = checksums(&[("Acme-Mini-Top-1.00.tar.gz", b"another")], true);
    std::fs::write(&sums, bad).unwrap();
    let (_, ran) = cpanm("mismatch", &["--verify", "--verbose"]);
    assert_ne!(ran.code, Some(0), "{}", ran.show());
    let output = format!("{}{}", ran.stdout, ran.stderr);
    assert!(output.contains("Checksum mismatch"), "{}", ran.show());
}
