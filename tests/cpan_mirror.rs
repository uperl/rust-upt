//! Integration tests for `upt cpan install` and `test` with `--source mirror`, and for
//! `upt cpantesters`.
//!
//! A CPAN mirror is stood up two ways — a throwaway in-process HTTP server, and
//! a plain directory reached with a `file://` URL — each serving a
//! `modules/02packages.details.txt.gz` index and the `authors/id/...` tarballs
//! for a handful of `Acme-UPT-*` / `Acme::UPT::*` distributions built on the
//! fly, so nothing here can collide with real CPAN modules. `--metacpan-base-url`
//! points at a dead host, so the runs only succeed if mirror mode resolves
//! everything from the index without touching MetaCPAN.
//!
//! The `Acme-UPT-Top` distribution declares one prerequisite in each of the
//! `configure`, `build`, `test` and `runtime` phases; the tests check that all
//! four land in a throwaway install base, except that the `test`-phase one is
//! installed only when `--no-test` is *not* given.
//!
//! Requires `perl`, `make` and `tar` on `PATH`; skipped otherwise.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cpan_packagedetails::{Entry, PackageDetails};
use serde_json::Value;

/// A self-deleting scratch directory under the system temp dir.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("upt-cpan-it-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tool_available(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// One mock distribution: `Acme-UPT-<leaf>` providing `Acme::UPT::<leaf>`.
struct MockDist {
    /// e.g. `Acme-UPT-Top`.
    dist: &'static str,
    /// e.g. `Acme::UPT::Top`.
    module: String,
    /// Extra arguments spliced into `WriteMakefile(...)`.
    makefile_extra: &'static str,
    /// The `prereqs` object for `META.json`.
    prereqs: &'static str,
    /// `t/` test files as `(name, body)`.
    tests: &'static [(&'static str, &'static str)],
    /// The `dynamic_config` of `META.json`.
    dynamic: bool,
    /// Whether there is a `META.json`.
    meta: bool,
    /// What it has for `x_static_install`, as JSON.
    static_install: Option<&'static str>,
    /// More files, as `(path, content)`, or others than there would be.
    files: &'static [(&'static str, &'static str)],
}

impl MockDist {
    fn new(
        dist: &'static str,
        makefile_extra: &'static str,
        prereqs: &'static str,
        tests: &'static [(&'static str, &'static str)],
    ) -> Self {
        MockDist {
            dist,
            module: dist.replace('-', "::"),
            makefile_extra,
            prereqs,
            tests,
            dynamic: false,
            meta: true,
            static_install: None,
            files: &[],
        }
    }

    /// The same, but `Makefile.PL` may add prerequisites to those in `META.json`.
    fn dynamic(self) -> Self {
        MockDist {
            dynamic: true,
            ..self
        }
    }

    /// The same, but with this for `x_static_install`.
    fn declares(self, version: &'static str) -> Self {
        MockDist {
            static_install: Some(version),
            ..self
        }
    }

    /// The same, but with these files.
    fn with_files(self, files: &'static [(&'static str, &'static str)]) -> Self {
        MockDist { files, ..self }
    }

    /// The same, but without `META.json`.
    fn without_meta(self) -> Self {
        MockDist {
            meta: false,
            ..self
        }
    }

    fn dir_name(&self) -> String {
        format!("{}-1.00", self.dist)
    }

    fn archive_name(&self) -> String {
        format!("{}-1.00.tar.gz", self.dist)
    }

    /// The archive path relative to `authors/id/`, and the `path` column in
    /// `02packages`.
    fn author_rel_path(&self) -> String {
        format!("A/AC/ACME/{}", self.archive_name())
    }

    /// Write the distribution source tree under `parent/<dist>-1.00/`.
    fn write_tree(&self, parent: &Path) {
        let root = parent.join(self.dir_name());
        let leaf = self.dist.rsplit('-').next().unwrap();
        std::fs::create_dir_all(root.join("lib/Acme/UPT")).unwrap();
        if !self.tests.is_empty() {
            std::fs::create_dir_all(root.join("t")).unwrap();
        }

        std::fs::write(
            root.join("Makefile.PL"),
            format!(
                "use ExtUtils::MakeMaker;\nWriteMakefile(\n  NAME => '{}',\n  VERSION => '1.00',\n{}\n);\n",
                self.module, self.makefile_extra
            ),
        )
        .unwrap();

        std::fs::write(
            root.join("META.json"),
            format!(
                "{{\"name\":\"{}\",\"version\":\"1.00\",\"dynamic_config\":{},\
                 \"release_status\":\"stable\",\"meta-spec\":{{\"version\":2}},{}\
                 \"prereqs\":{}}}",
                self.dist,
                u8::from(self.dynamic),
                self.static_install
                    .map_or(String::new(), |v| format!("\"x_static_install\":{v},")),
                self.prereqs
            ),
        )
        .unwrap();

        if !self.meta {
            std::fs::remove_file(root.join("META.json")).unwrap();
        }

        std::fs::write(
            root.join(format!("lib/Acme/UPT/{leaf}.pm")),
            format!("package {};\nour $VERSION = '1.00';\n1;\n", self.module),
        )
        .unwrap();

        for (name, body) in self.tests {
            std::fs::write(root.join("t").join(name), body).unwrap();
        }
        for (path, content) in self.files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }

    /// `tar czf -` the source tree; returns the gzip bytes.
    fn tarball(&self, parent: &Path) -> Vec<u8> {
        let out = Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(parent)
            .arg(self.dir_name())
            .output()
            .expect("run tar");
        assert!(
            out.status.success(),
            "tar failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }
}

/// What the mock mirror serves.
struct Mirror {
    /// `modules/02packages.details.txt.gz` bytes.
    index_gz: Vec<u8>,
    /// archive base name -> tarball bytes.
    archives: HashMap<String, Vec<u8>>,
}

/// Start the mock mirror on `127.0.0.1:0`; returns the bound port. The accept
/// loop runs on a detached thread for the life of the test process.
fn start_server(mirror: Mirror) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let port = listener.local_addr().unwrap().port();
    let mirror = Arc::new(mirror);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mirror = Arc::clone(&mirror);
            std::thread::spawn(move || handle(&mut stream, &mirror));
        }
    });
    port
}

fn handle(stream: &mut TcpStream, mirror: &Mirror) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
            break;
        }
    }

    let text = String::from_utf8_lossy(&buf);
    let path = text
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .unwrap_or("/");

    if path == "/modules/02packages.details.txt.gz" {
        respond(stream, "200 OK", "application/gzip", &mirror.index_gz);
    } else if let Some(rest) = path.strip_prefix("/authors/id/") {
        let base = rest.rsplit('/').next().unwrap_or("");
        match mirror.archives.get(base) {
            Some(bytes) => respond(stream, "200 OK", "application/gzip", bytes),
            None => respond(stream, "404 Not Found", "text/plain", b"unknown archive"),
        }
    } else {
        respond(stream, "404 Not Found", "text/plain", b"not found");
    }
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

/// The five mock distributions. `Acme-UPT-Top` carries one prerequisite per
/// phase; the leaf dists carry none but the build tool.
fn mock_dists() -> Vec<MockDist> {
    const LEAF_PREREQS: &str = r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}}}"#;
    vec![
        MockDist::new(
            "Acme-UPT-Top",
            "  CONFIGURE_REQUIRES => { 'Acme::UPT::Configure' => 0 },\n  \
             BUILD_REQUIRES => { 'Acme::UPT::Build' => 0 },\n  \
             TEST_REQUIRES => { 'Acme::UPT::Test' => 0 },\n  \
             PREREQ_PM => { 'Acme::UPT::Runtime' => 0 },",
            r#"{
                "configure":{"requires":{"ExtUtils::MakeMaker":"0","Acme::UPT::Configure":"0"}},
                "build":{"requires":{"Acme::UPT::Build":"0"}},
                "test":{"requires":{"Acme::UPT::Test":"0"}},
                "runtime":{"requires":{"Acme::UPT::Runtime":"0"}}
            }"#,
            &[(
                "00-load.t",
                "use strict; use warnings;\n\
                 use Test::More tests => 2;\n\
                 use_ok('Acme::UPT::Runtime');\n\
                 use_ok('Acme::UPT::Test');\n",
            )],
        ),
        MockDist::new("Acme-UPT-Configure", "", LEAF_PREREQS, &[]),
        MockDist::new("Acme-UPT-Build", "", LEAF_PREREQS, &[]),
        MockDist::new("Acme-UPT-Test", "", LEAF_PREREQS, &[]),
        MockDist::new("Acme-UPT-Runtime", "", LEAF_PREREQS, &[]),
    ]
}

/// Build the `upt cpan install Acme::UPT::Top` command against `mirror_base`,
/// with a fresh install base / cache / config for `tag`. Returns
/// `(cmd, install_base, cpan_cache_dir)`.
fn build_cmd(
    root: &Path,
    tag: &str,
    mirror_base: &str,
    no_test: bool,
    source: &str,
) -> (Command, PathBuf, PathBuf) {
    let install_base = root.join(format!("install-{tag}"));
    let cache_home = root.join(format!("cache-{tag}"));
    let home = root.join(format!("home-{tag}"));
    std::fs::create_dir_all(&cache_home).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let config = root.join(format!("config-{tag}.toml"));
    std::fs::write(
        &config,
        format!(
            "[perl.itest]\n\
             perl = \"perl\"\n\
             make = \"make\"\n\
             install-base = {:?}\n\
             lib = [{:?}]\n",
            install_base,
            install_base.join("lib/perl5"),
        ),
    )
    .unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
    cmd.args(["--config"]).arg(&config).args([
        "cpan",
        "install",
        "--perl",
        "itest",
        "--source",
        source,
        // A dead host: mirror mode must not touch MetaCPAN.
        "--metacpan-base-url",
        "http://127.0.0.1:1/",
        "--mirror-base-url",
        mirror_base,
    ]);
    if no_test {
        cmd.arg("--no-test");
    }
    cmd.arg("Acme::UPT::Top");

    cmd.env("XDG_CACHE_HOME", &cache_home)
        .env("HOME", &home)
        .env_remove("PERL5LIB")
        .env_remove("PERLLIB")
        .env_remove("PERL_MM_OPT")
        .env_remove("PERL_MB_OPT")
        .env_remove("PERL_LOCAL_LIB_ROOT")
        .env_remove("NONINTERACTIVE_TESTING")
        .env_remove("AUTOMATED_TESTING")
        .env_remove("PERL_MM_USE_DEFAULT");

    (cmd, install_base, cache_home.join("upt/cpan"))
}

/// Run a `--source mirror` install and assert it succeeded; returns
/// `(stdout, install_base, cpan_cache_dir)`.
fn run_install(
    root: &Path,
    tag: &str,
    mirror_base: &str,
    no_test: bool,
) -> (String, PathBuf, PathBuf) {
    let (mut cmd, install_base, cpan_cache) = build_cmd(root, tag, mirror_base, no_test, "mirror");
    let out = cmd.output().expect("run upt cpan install");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "`upt cpan install` (no_test={no_test}) failed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    (stdout, install_base, cpan_cache)
}

/// Lay out a CPAN mirror on disk under `dir`: `modules/02packages.details.txt.gz`
/// plus every dist's tarball under `authors/id/`.
fn write_disk_mirror(dir: &Path, src: &Path, dists: &[MockDist]) {
    std::fs::create_dir_all(dir.join("modules")).unwrap();
    let mut index = PackageDetails::new();
    for dist in dists {
        dist.write_tree(src);
        let archive = dir.join("authors/id").join(dist.author_rel_path());
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(&archive, dist.tarball(src)).unwrap();
        index
            .add_entry(Entry::new(
                dist.module.clone(),
                Some("1.00".to_string()),
                dist.author_rel_path(),
            ))
            .unwrap();
    }
    std::fs::write(
        dir.join("modules/02packages.details.txt.gz"),
        index.to_gz_bytes().unwrap(),
    )
    .unwrap();
}

fn installed_module(install_base: &Path, module_path: &str) -> bool {
    install_base.join("lib/perl5").join(module_path).is_file()
}

/// A throwaway anonymous FTP server: greeting, `USER`/`PASS`/`TYPE`, `PASV`,
/// `RETR <path>` from an in-memory map, `QUIT`. Just enough for `fetch_ftp`.
fn start_ftp_server(files: HashMap<String, Vec<u8>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ftp");
    let port = listener.local_addr().unwrap().port();
    let files = Arc::new(files);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let files = Arc::clone(&files);
            std::thread::spawn(move || ftp_session(stream, &files));
        }
    });
    port
}

fn ftp_session(mut ctrl: TcpStream, files: &HashMap<String, Vec<u8>>) {
    let mut reader = BufReader::new(ctrl.try_clone().unwrap());
    let _ = ctrl.write_all(b"220 mock ftp\r\n");
    let mut data_listener: Option<TcpListener> = None;

    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end();
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        match cmd.to_ascii_uppercase().as_str() {
            "USER" => {
                let _ = ctrl.write_all(b"331 need password\r\n");
            }
            "PASS" => {
                let _ = ctrl.write_all(b"230 logged in\r\n");
            }
            "TYPE" => {
                let _ = ctrl.write_all(b"200 ok\r\n");
            }
            "PASV" => {
                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                let p = l.local_addr().unwrap().port();
                data_listener = Some(l);
                let _ = ctrl.write_all(
                    format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        p >> 8,
                        p & 0xff
                    )
                    .as_bytes(),
                );
            }
            "RETR" => match files.get(arg) {
                Some(bytes) => {
                    let _ = ctrl.write_all(b"150 opening data connection\r\n");
                    if let Some(l) = data_listener.take()
                        && let Ok((mut d, _)) = l.accept()
                    {
                        let _ = d.write_all(bytes);
                        let _ = d.shutdown(Shutdown::Both);
                    }
                    let _ = ctrl.write_all(b"226 transfer complete\r\n");
                }
                None => {
                    let _ = ctrl.write_all(b"550 no such file\r\n");
                }
            },
            "QUIT" => {
                let _ = ctrl.write_all(b"221 bye\r\n");
                break;
            }
            other => {
                eprintln!("mock ftp: unhandled command {other:?}");
                let _ = ctrl.write_all(b"200 ok\r\n");
            }
        }
    }
}

#[test]
fn mirror_mode_installs_phase_deps_and_respects_no_test() {
    for tool in ["perl", "make", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan mirror integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("mirror");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Build every mock dist tree + tarball, and a `02packages` index pointing at
    // each one under `authors/id/A/AC/ACME/`.
    let dists = mock_dists();
    let mut archives: HashMap<String, Vec<u8>> = HashMap::new();
    let mut index = PackageDetails::new();
    for dist in &dists {
        dist.write_tree(&src);
        archives.insert(dist.archive_name(), dist.tarball(&src));
        index
            .add_entry(Entry::new(
                dist.module.clone(),
                Some("1.00".to_string()),
                dist.author_rel_path(),
            ))
            .unwrap();
    }
    let mirror = Mirror {
        index_gz: index.to_gz_bytes().unwrap(),
        archives,
    };
    let base = format!("http://127.0.0.1:{}/", start_server(mirror));

    // --- sanity: `--source metacpan` points at a dead host and cannot resolve
    // anything, so only mirror mode (the `02packages` index) makes this work.
    let (mut cmd, no_install, _) = build_cmd(tmp.path(), "metacpan", &base, true, "metacpan");
    let out = cmd.output().expect("run upt cpan install (metacpan mode)");
    assert!(
        !out.status.success(),
        "`--source metacpan` should fail against the dead MetaCPAN host"
    );
    assert!(
        !installed_module(&no_install, "Acme/UPT/Top.pm"),
        "nothing is installed when resolution fails"
    );

    // --- with --no-test: the test-phase prerequisite must NOT be installed.
    let (stdout, install, cpan_cache) = run_install(tmp.path(), "notest", &base, true);

    assert!(
        installed_module(&install, "Acme/UPT/Top.pm"),
        "Top itself was installed\n{stdout}"
    );
    for phase_mod in ["Configure", "Build", "Runtime"] {
        assert!(
            installed_module(&install, &format!("Acme/UPT/{phase_mod}.pm")),
            "{phase_mod}-phase prerequisite installed (--no-test)\n{stdout}"
        );
    }
    assert!(
        !installed_module(&install, "Acme/UPT/Test.pm"),
        "test-phase prerequisite must be skipped with --no-test\n{stdout}"
    );
    assert!(
        stdout.contains("Acme-UPT-Top-1.00  install  ok"),
        "per-step summary line on stdout\n{stdout}"
    );
    assert!(
        !stdout.contains("Acme-UPT-Test-1.00  install  ok"),
        "the test dist must not be installed with --no-test\n{stdout}"
    );

    // The run directory carries the per-step JSON, with the same body
    // `upt dist <step> --json` produces.
    let run_dir = std::fs::read_dir(&cpan_cache)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("a run directory was created");
    for step in ["pre-configure", "configure", "build", "install"] {
        let json = run_dir.join(format!("Acme-UPT-Top-1.00.{step}.json"));
        let text = std::fs::read_to_string(&json)
            .unwrap_or_else(|e| panic!("read {}: {e}", json.display()));
        assert!(
            text.contains("\"success\": true"),
            "{step}.json records success\n{text}"
        );
    }
    assert!(
        !run_dir.join("Acme-UPT-Top-1.00.test.json").exists(),
        "no test.json when the test step is skipped"
    );

    // --- without --no-test: the test-phase prerequisite IS installed.
    let (stdout, install, _) = run_install(tmp.path(), "full", &base, false);

    for phase_mod in ["Configure", "Build", "Runtime", "Test"] {
        assert!(
            installed_module(&install, &format!("Acme/UPT/{phase_mod}.pm")),
            "{phase_mod}-phase prerequisite installed (full run)\n{stdout}"
        );
    }
    assert!(
        stdout.contains("Acme-UPT-Test-1.00  install  ok"),
        "the test dist is installed on a full run\n{stdout}"
    );
    assert!(
        stdout.contains("Acme-UPT-Top-1.00  test  ok"),
        "Top's own test step runs on a full run\n{stdout}"
    );
}

#[test]
fn mirror_mode_works_against_a_file_url() {
    for tool in ["perl", "make", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan file-url integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("fileurl");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();

    // A CPAN mirror on local disk, reached with no HTTP server at all.
    let mirror_dir = tmp.path().join("mirror");
    write_disk_mirror(&mirror_dir, &src, &mock_dists());
    let base = format!("file://{}", mirror_dir.display());

    let (stdout, install, _) = run_install(tmp.path(), "fileurl", &base, true);

    for phase_mod in ["Top", "Configure", "Build", "Runtime"] {
        assert!(
            installed_module(&install, &format!("Acme/UPT/{phase_mod}.pm")),
            "{phase_mod} installed from the file:// mirror\n{stdout}"
        );
    }
    assert!(
        !installed_module(&install, "Acme/UPT/Test.pm"),
        "test-phase prerequisite skipped with --no-test\n{stdout}"
    );
    assert!(
        stdout.contains("Acme-UPT-Top-1.00  install  ok"),
        "per-step summary line on stdout\n{stdout}"
    );
}

#[test]
fn mirror_mode_works_against_an_ftp_url() {
    for tool in ["perl", "make", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan ftp integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("ftp");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();

    // The mirror lives entirely in the mock FTP server: RETR paths -> bytes.
    let dists = mock_dists();
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut index = PackageDetails::new();
    for dist in &dists {
        dist.write_tree(&src);
        files.insert(
            format!("/authors/id/{}", dist.author_rel_path()),
            dist.tarball(&src),
        );
        index
            .add_entry(Entry::new(
                dist.module.clone(),
                Some("1.00".to_string()),
                dist.author_rel_path(),
            ))
            .unwrap();
    }
    files.insert(
        "/modules/02packages.details.txt.gz".to_string(),
        index.to_gz_bytes().unwrap(),
    );

    let base = format!("ftp://127.0.0.1:{}", start_ftp_server(files));
    let (stdout, install, _) = run_install(tmp.path(), "ftp", &base, true);

    for phase_mod in ["Top", "Configure", "Build", "Runtime"] {
        assert!(
            installed_module(&install, &format!("Acme/UPT/{phase_mod}.pm")),
            "{phase_mod} installed from the ftp:// mirror\n{stdout}"
        );
    }
    assert!(
        !installed_module(&install, "Acme/UPT/Test.pm"),
        "test-phase prerequisite skipped with --no-test\n{stdout}"
    );
    assert!(
        stdout.contains("Acme-UPT-Top-1.00  install  ok"),
        "per-step summary line on stdout\n{stdout}"
    );
}

/// Publish `Acme-UPT-Again-<version>` on the disk mirror `dir`, as its only
/// release. Its module stays at 0.5, and it needs `Acme::UPT::Runtime`.
fn publish_again(dir: &Path, src: &Path, version: &str) {
    let name = format!("Acme-UPT-Again-{version}");
    let root = src.join(&name);
    std::fs::create_dir_all(root.join("lib/Acme/UPT")).unwrap();
    std::fs::write(
        root.join("Makefile.PL"),
        format!(
            "use ExtUtils::MakeMaker;\nWriteMakefile(NAME => 'Acme::UPT::Again', \
             VERSION => '{version}', PREREQ_PM => {{ 'Acme::UPT::Runtime' => 0 }});\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("META.json"),
        format!(
            r#"{{"name":"Acme-UPT-Again","version":"{version}","dynamic_config":0,
                "release_status":"stable","meta-spec":{{"version":2}},
                "prereqs":{{"runtime":{{"requires":{{"Acme::UPT::Runtime":"0"}}}}}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("lib/Acme/UPT/Again.pm"),
        "package Acme::UPT::Again;\nour $VERSION = '0.5';\n1;\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("lib/Acme/UPT/Again")).unwrap();
    std::fs::write(
        root.join("lib/Acme/UPT/Again/Extra.pm"),
        "package Acme::UPT::Again::Extra;\nour $VERSION = '0.5';\n1;\n",
    )
    .unwrap();
    let rel = format!("A/AC/ACME/{name}.tar.gz");
    let archive = dir.join("authors/id").join(&rel);
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(src)
        .arg(&name)
        .status()
        .expect("run tar");
    assert!(status.success());

    let mut index = PackageDetails::new();
    let runtime = "A/AC/ACME/Acme-UPT-Runtime-1.00.tar.gz".to_string();
    for (module, version, path) in [
        ("Acme::UPT::Again", "0.5", rel),
        ("Acme::UPT::Runtime", "1.00", runtime),
    ] {
        index
            .add_entry(Entry::new(
                module.to_string(),
                Some(version.to_string()),
                path,
            ))
            .unwrap();
    }
    std::fs::write(
        dir.join("modules/02packages.details.txt.gz"),
        index.to_gz_bytes().unwrap(),
    )
    .unwrap();
}

#[test]
fn what_is_current_is_skipped_unless_reinstalling() {
    for tool in ["perl", "make", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan reinstall integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("reinstall");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let mirror_dir = tmp.path().join("mirror");
    write_disk_mirror(&mirror_dir, &src, &mock_dists());
    let base = format!("file://{}", mirror_dir.display());

    // Every run uses the same install base.
    let run = |args: &[&str]| {
        let (template, install, _) = build_cmd(tmp.path(), "again", &base, true, "mirror");
        let mut cmd = Command::new(template.get_program());
        // All but the module that `build_cmd` asks for.
        let count = template.get_args().count();
        cmd.args(template.get_args().take(count - 1)).args(args);
        for (key, value) in template.get_envs() {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        let out = cmd.output().expect("run upt cpan install");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args:?}\n{stdout}\n{stderr}");
        assert!(!stderr.contains("could not record"), "{stderr}");
        (stdout, install)
    };
    let installed = |out: &str, release: &str| out.contains(&format!("{release}  install  ok"));

    publish_again(&mirror_dir, &src, "1.9");
    let (out, install) = run(&["Acme::UPT::Again"]);
    assert!(installed(&out, "Acme-UPT-Again-1.9"), "absent\n{out}");
    assert!(installed(&out, "Acme-UPT-Runtime-1.00"), "{out}");

    // By module or by distribution name.
    let module_skipped = "install  skipped (Acme::UPT::Again is up to date)";
    let dist_skipped = "install  skipped (already installed)";
    for (spec, skipped) in [
        ("Acme::UPT::Again", module_skipped),
        ("Acme-UPT-Again", dist_skipped),
    ] {
        let (out, _) = run(&[spec]);
        let line = format!("Acme-UPT-Again-1.9  {skipped}");
        assert!(out.contains(&line), "current\n{out}");
        assert!(!out.contains("fetch"), "nothing is downloaded\n{out}");
    }

    let (out, _) = run(&["--reinstall", "Acme::UPT::Again"]);
    assert!(installed(&out, "Acme-UPT-Again-1.9"), "forced\n{out}");
    assert!(
        !out.contains("Acme-UPT-Runtime"),
        "prerequisites are not reinstalled\n{out}"
    );

    // A new release, in which the module still has the same version: that is
    // current, but the distribution is not.
    publish_again(&mirror_dir, &src, "1.91");
    let (out, _) = run(&["Acme::UPT::Again"]);
    assert!(out.contains(module_skipped), "unchanged\n{out}");
    let (out, _) = run(&["Acme-UPT-Again"]);
    assert!(installed(&out, "Acme-UPT-Again-1.91"), "outdated\n{out}");
    let (out, _) = run(&["Acme-UPT-Again"]);
    assert!(out.contains(dist_skipped), "{out}");

    // Another module of the release has gone missing.
    let lib = install.join("lib/perl5/Acme/UPT");
    std::fs::remove_file(lib.join("Again/Extra.pm")).unwrap();
    let (out, _) = run(&["Acme::UPT::Again"]);
    assert!(out.contains(module_skipped), "still there\n{out}");
    let (out, _) = run(&["Acme-UPT-Again"]);
    assert!(installed(&out, "Acme-UPT-Again-1.91"), "incomplete\n{out}");

    // Without a version in the module, neither can be confirmed.
    for spec in ["Acme::UPT::Again", "Acme-UPT-Again"] {
        let module = lib.join("Again.pm");
        std::fs::remove_file(&module).unwrap();
        std::fs::write(&module, "package Acme::UPT::Again;\n1;\n").unwrap();
        let (out, _) = run(&[spec]);
        assert!(installed(&out, "Acme-UPT-Again-1.91"), "unknown\n{out}");
    }
}

/// The one run directory under `cpan_cache`.
fn run_dir(cpan_cache: &Path) -> PathBuf {
    std::fs::read_dir(cpan_cache)
        .unwrap()
        .filter_map(Result::ok)
        // Not `latest`, which is a link to it.
        .find(|entry| entry.file_type().unwrap().is_dir())
        .expect("a run directory was created")
        .path()
}

/// Make `cmd` install `spec` like [`build_cmd`] does, with tests; returns the
/// cache directory. More arguments can be added.
fn install_cmd(cmd: &mut Command, root: &Path, tag: &str, base: &str, spec: &str) -> PathBuf {
    let (template, _, cache) = build_cmd(root, tag, base, false, "mirror");
    // All but the module that `build_cmd` asks for.
    let count = template.get_args().count();
    cmd.args(template.get_args().take(count - 1)).arg(spec);
    for (key, value) in template.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    cache
}

/// Run `cmd`, and create the file `go` once all of `seen` has been on its
/// standard error. Returns the exit code, stdout without the lines that have the
/// path of the run, and stderr.
fn run_live(mut cmd: Command, go: &Path, seen: &[&str]) -> (Option<i32>, String, String) {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("run upt cpan install");
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let mut stderr = String::new();
    while reader.read_line(&mut stderr).unwrap() > 0 {
        if seen.iter().all(|text| stderr.contains(text)) {
            std::fs::write(go, "").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.starts_with("run: ") && !line.starts_with("logs: "))
        .map(|line| format!("{line}\n"))
        .collect();
    (out.status.code(), stdout, stderr)
}

/// `Acme-UPT-Loud`, which needs `Acme-UPT-Quiet`. Each writes to both streams
/// when it is configured. `Loud` then waits for the file named by `UPT_TEST_GO`,
/// if that is set, and its test fails if `UPT_TEST_FAIL` is.
fn loud_dists() -> Vec<MockDist> {
    vec![
        MockDist::new(
            "Acme-UPT-Loud",
            r#"  do {
                $| = 1;
                print "loud on stdout\n";
                print STDERR "loud on stderr\n";
                if (my $go = $ENV{UPT_TEST_GO}) {
                    for (1 .. 200) { last if -e $go; select undef, undef, undef, 0.1 }
                    die "nobody saw the output" unless -e $go;
                }
                ();
            },
            PREREQ_PM => { 'Acme::UPT::Quiet' => 0 },"#,
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
                "runtime":{"requires":{"Acme::UPT::Quiet":"0"}}}"#,
            &[(
                "loud.t",
                "print qq(1..1\\n);\nprint STDERR qq(tested on stderr\\n);\n\
                 print $ENV{UPT_TEST_FAIL} ? qq(not ok 1\\n) : qq(ok 1\\n);\n",
            )],
        ),
        MockDist::new(
            "Acme-UPT-Quiet",
            r#"  do { print "quiet on stdout\n"; print STDERR "quiet on stderr\n"; () },"#,
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}}}"#,
            &[],
        ),
    ]
}

#[test]
fn verbose_shows_output_live_and_logs_are_kept_either_way() {
    for tool in ["perl", "make", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan verbose integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("verbose");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let mirror_dir = tmp.path().join("mirror");
    write_disk_mirror(&mirror_dir, &src, &loud_dists());
    let base = format!("file://{}", mirror_dir.display());

    // In its own install base; returns the exit code, stdout, stderr and the run
    // directory.
    let run = |tag: &str, flag: Option<&str>, fail: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        let cache = install_cmd(&mut cmd, tmp.path(), tag, &base, "Acme::UPT::Loud");
        cmd.args(flag);
        if fail {
            cmd.env("UPT_TEST_FAIL", "1");
        }
        let go = tmp.path().join(format!("go-{tag}"));
        if flag.is_some() {
            cmd.env("UPT_TEST_GO", &go);
        }
        let seen = ["loud on stdout\n", "loud on stderr\n"];
        let (code, stdout, stderr) = run_live(cmd, &go, &seen);
        (code, stdout, stderr, run_dir(&cache))
    };

    for fail in [false, true] {
        let mut modes = Vec::new();
        for (name, flag) in [
            ("default", None),
            ("short", Some("-v")),
            ("long", Some("--verbose")),
        ] {
            let (code, stdout, stderr, dir) = run(&format!("{name}-{fail}"), flag, fail);
            let context = format!("{name}, fail: {fail}\n{stdout}\n{stderr}");
            let shown = [
                "loud on stdout",
                "loud on stderr",
                "quiet on stdout",
                "quiet on stderr",
                "tested on stderr",
            ];
            for text in shown {
                assert!(!stdout.contains(text), "{text}: {context}");
                assert_eq!(stderr.contains(text), flag.is_some(), "{text}: {context}");
            }

            // Each distribution has its own log, and all of it.
            let read = |path: &Path| std::fs::read_to_string(path).unwrap();
            let loud = read(&dir.join("Acme-UPT-Loud-1.00/install.log"));
            let quiet = read(&dir.join("Acme-UPT-Quiet-1.00/install.log"));
            let all = read(&dir.join("install.log"));
            for text in shown {
                assert_eq!(loud.contains(text), !text.starts_with("quiet"), "{context}");
                assert_eq!(quiet.contains(text), text.starts_with("quiet"), "{context}");
                assert!(all.contains(text), "{text}: {context}");
            }
            for step in ["configure", "build", "test", "install"] {
                let header = format!("Acme-UPT-Quiet-1.00  {step} =====");
                assert!(quiet.contains(&header), "{quiet}");
                let header = format!("Acme-UPT-Loud-1.00  {step} =====");
                let ran = !fail || step != "install";
                assert_eq!(loud.contains(&header), ran, "{loud}");
            }
            assert_eq!(code, Some(i32::from(fail)), "{context}");
            if fail {
                assert!(
                    stderr.contains("Acme-UPT-Loud-1.00/install.log"),
                    "{context}"
                );
            }
            modes.push(stdout);
        }
        // What is done, and reported, does not depend on it.
        assert_eq!(modes[0], modes[1]);
        assert_eq!(modes[0], modes[2]);
    }
}

#[test]
fn a_build_cannot_damage_its_log() {
    for tool in ["perl", "make", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan log integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("rude");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    // It overwrites its log when it is configured, and replaces it by a link to
    // another file when it is tested.
    let rude = MockDist::new(
        "Acme-UPT-Rude",
        r#"  do {
            print "rude configure\n";
            open my $log, '>', 'install.log' or die $!;
            print $log "overwritten\n";
            close $log;
            ();
        },"#,
        r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}}}"#,
        &[(
            "rude.t",
            "print qq(1..1\\n);\nprint STDERR qq(rude test\\n);\n\
             unlink 'install.log' or die $!;\n\
             symlink $ENV{UPT_TEST_OTHER}, 'install.log' or die $!;\n\
             print $ENV{UPT_TEST_FAIL} ? qq(not ok 1\\n) : qq(ok 1\\n);\n",
        )],
    );
    let mirror_dir = tmp.path().join("mirror");
    write_disk_mirror(&mirror_dir, &src, &[rude]);
    let base = format!("file://{}", mirror_dir.display());
    let other = tmp.path().join("other");
    std::fs::write(&other, "precious").unwrap();

    for fail in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        let tag = format!("rude-{fail}");
        let cache = install_cmd(&mut cmd, tmp.path(), &tag, &base, "Acme::UPT::Rude");
        cmd.env("UPT_TEST_OTHER", &other);
        if fail {
            cmd.env("UPT_TEST_FAIL", "1");
        }
        let out = cmd.output().expect("run upt cpan install");
        assert_eq!(out.status.code(), Some(i32::from(fail)), "{out:?}");

        let dir = run_dir(&cache);
        let path = dir.join("Acme-UPT-Rude-1.00/install.log");
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        let log = std::fs::read_to_string(&path).unwrap();
        for text in ["configure =====\n", "rude configure\n", "rude test\n"] {
            assert!(log.contains(text), "{text}: {log}");
        }
        assert!(!log.contains("overwritten"), "{log}");
        assert_eq!(log.contains("install =====\n"), !fail, "{log}");
        let original = dir.join("Acme-UPT-Rude-1.00.install.log");
        assert_eq!(std::fs::read_to_string(original).unwrap(), log);
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "precious");
    }
}

/// Publish `Acme-UPT-Built-1.00` on the disk mirror `dir`, as all there is. Its
/// `Build.PL` and the `Build` script that writes only report how they are run,
/// so `Module::Build` is not needed. `Build test` waits for `UPT_TEST_GO`.
fn publish_built(dir: &Path, src: &Path) {
    let name = "Acme-UPT-Built-1.00";
    let root = src.join(name);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("META.json"),
        r#"{"name":"Acme-UPT-Built","version":"1.00","dynamic_config":0,
            "release_status":"stable","meta-spec":{"version":2},
            "prereqs":{"configure":{"requires":{"Module::Build::AcmeUPT":"0"}}}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("Build.PL"),
        r#"$| = 1;
print "Build.PL got [@ARGV]\n";
print STDERR "Build.PL on stderr\n";
open my $build, '>', 'Build' or die $!;
print $build <<'END';
$| = 1;
die "not in the build directory" unless -e 'Build.PL';
print "Build got [@ARGV]\n";
print STDERR "Build [@ARGV] on stderr\n";
if ("@ARGV" eq 'test') {
    my $go = $ENV{UPT_TEST_GO};
    for (1 .. 200) { last if -e $go; select undef, undef, undef, 0.1 }
    die "nobody saw the output" unless -e $go;
}
END
close $build or die $!;
"#,
    )
    .unwrap();

    let path = format!("A/AC/ACME/{name}.tar.gz");
    let archive = dir.join("authors/id").join(&path);
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    std::fs::create_dir_all(dir.join("modules")).unwrap();
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(src)
        .arg(name)
        .status()
        .expect("run tar");
    assert!(status.success());
    let mut index = PackageDetails::new();
    let version = Some("1.00".to_string());
    index
        .add_entry(Entry::new("Acme::UPT::Built".to_string(), version, path))
        .unwrap();
    std::fs::write(
        dir.join("modules/02packages.details.txt.gz"),
        index.to_gz_bytes().unwrap(),
    )
    .unwrap();
}

#[test]
fn a_distribution_with_a_build_pl_is_run_and_logged_like_others() {
    for tool in ["perl", "tar"] {
        if !tool_available(tool) {
            eprintln!("skipping cpan Build.PL integration test: `{tool}` not on PATH");
            return;
        }
    }

    let tmp = TempDir::new("built");
    let src = tmp.path().join("src");
    let mirror_dir = tmp.path().join("mirror");
    publish_built(&mirror_dir, &src);
    let base = format!("file://{}", mirror_dir.display());

    for (tag, flags, configure) in [
        ("plain", &["-v"][..], "Build.PL got []\n"),
        (
            "pure",
            &["-v", "--pure-perl"][..],
            "Build.PL got [--pureperl-only]\n",
        ),
    ] {
        // Its configure prerequisite, already installed.
        let lib = tmp.path().join(format!("install-{tag}/lib/perl5"));
        std::fs::create_dir_all(lib.join("Module/Build")).unwrap();
        let text = "package Module::Build::AcmeUPT;\nour $VERSION = '1';\n1;\n";
        std::fs::write(lib.join("Module/Build/AcmeUPT.pm"), text).unwrap();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        let cache = install_cmd(&mut cmd, tmp.path(), tag, &base, "Acme::UPT::Built");
        let go = tmp.path().join(format!("go-{tag}"));
        cmd.args(flags).env("UPT_TEST_GO", &go);
        // The test step ends only once these have been seen.
        let seen = ["Build got [test]\n", "Build [test] on stderr\n"];
        let (code, stdout, stderr) = run_live(cmd, &go, &seen);
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
        for step in ["configure", "build", "test", "install"] {
            let line = format!("Acme-UPT-Built-1.00  {step}  ok\n");
            assert!(stdout.contains(&line), "{stdout}");
        }

        // This is all there is to log, in order.
        let mut expected =
            format!("===== Acme-UPT-Built-1.00  configure =====\n{configure}Build.PL on stderr\n");
        for (step, target) in [("build", ""), ("test", "test"), ("install", "install")] {
            expected += &format!(
                "===== Acme-UPT-Built-1.00  {step} =====\n\
                 Build got [{target}]\nBuild [{target}] on stderr\n"
            );
        }
        assert!(stderr.contains(&expected), "{stderr}");
        let dir = run_dir(&cache);
        for log in [
            "Acme-UPT-Built-1.00/install.log",
            "Acme-UPT-Built-1.00.install.log",
            "install.log",
        ] {
            let text = std::fs::read_to_string(dir.join(log)).unwrap();
            assert_eq!(text, expected, "{log}");
        }
    }
}

/// A disk mirror with `dists`, to run `upt cpan` commands against.
struct TestMirror {
    tmp: TempDir,
    base: String,
}

/// How a command went.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    install_base: PathBuf,
    run_dir: PathBuf,
}

impl TestMirror {
    /// `None`, with a message, when the tools it takes are not there.
    fn new(tag: &str, dists: &[MockDist]) -> Option<Self> {
        for tool in ["perl", "make", "tar"] {
            if !tool_available(tool) {
                eprintln!("skipping cpan {tag} integration test: `{tool}` not on PATH");
                return None;
            }
        }
        let tmp = TempDir::new(tag);
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mirror_dir = tmp.path().join("mirror");
        write_disk_mirror(&mirror_dir, &src, dists);
        let base = format!("file://{}", mirror_dir.display());
        Some(TestMirror { tmp, base })
    }

    /// Run `upt cpan` with `args`, the first of which is the subcommand. Runs with
    /// the same `tag` have the same install base.
    fn run(&self, tag: &str, args: &[&str], env: &[(&str, &str)]) -> Ran {
        self.run_in(self.tmp.path(), tag, args, env)
    }

    /// The same, in the directory `cwd`.
    fn run_in(&self, cwd: &Path, tag: &str, args: &[&str], env: &[(&str, &str)]) -> Ran {
        let (mut cmd, install_base) = self.command(cwd, tag, args, env);
        Ran::new(cmd.output().expect("run upt cpan"), install_base)
    }

    /// The command for that, and the install base.
    fn command(
        &self,
        cwd: &Path,
        tag: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> (Command, PathBuf) {
        let (template, install_base, _) =
            build_cmd(self.tmp.path(), tag, &self.base, false, "mirror");
        let mut cmd = Command::new(template.get_program());
        let count = template.get_args().count();
        for arg in template.get_args().take(count - 1) {
            cmd.arg(if arg == "install" {
                args[0].as_ref()
            } else {
                arg
            });
        }
        cmd.args(&args[1..]);
        for (key, value) in template.get_envs() {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        cmd.current_dir(cwd).envs(env.iter().copied());
        (cmd, install_base)
    }
}

impl Ran {
    fn new(out: std::process::Output, install_base: PathBuf) -> Self {
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let run_dir = stdout.lines().find_map(|line| line.strip_prefix("run: "));
        Ran {
            code: out.status.code(),
            run_dir: run_dir.unwrap_or_default().into(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            stdout,
            install_base,
        }
    }

    /// The steps reported as done for `Acme-UPT-<leaf>`, in order.
    fn steps(&self, leaf: &str) -> Vec<&str> {
        let prefix = format!("Acme-UPT-{leaf}-1.00  ");
        self.stdout
            .lines()
            .map(|line| line.strip_suffix(" (ephemeral)").unwrap_or(line))
            .filter_map(|line| line.strip_prefix(&prefix)?.strip_suffix("  ok"))
            .collect()
    }

    fn installed(&self, leaf: &str) -> bool {
        installed_module(&self.install_base, &format!("Acme/UPT/{leaf}.pm"))
    }

    fn show(&self) -> String {
        format!("{:?}\n{}\n{}", self.code, self.stdout, self.stderr)
    }
}

const TESTED: [&str; 5] = ["fetch", "pre-configure", "configure", "build", "test"];

#[test]
fn test_installs_prerequisites_but_not_the_target() {
    let Some(mirror) = TestMirror::new("test", &mock_dists()) else {
        return;
    };
    for (tag, args) in [
        ("tested", &["test", "Acme::UPT::Top"][..]),
        // Only prerequisites go untested, and the target's test prerequisites
        // are still needed.
        ("untested", &["test", "-n", "Acme::UPT::Top"]),
    ] {
        let ran = mirror.run(tag, args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.steps("Top"), TESTED, "{}", ran.show());
        assert!(!ran.installed("Top"), "{}", ran.show());
        for leaf in ["Configure", "Build", "Test", "Runtime"] {
            assert!(ran.installed(leaf), "{leaf}: {}", ran.show());
            let tested = ran.steps(leaf).contains(&"test");
            assert_eq!(tested, tag == "tested", "{leaf}: {}", ran.show());
        }
        // Nor is it recorded as installed, unlike the others.
        let records = find_dir(&ran.install_base, ".meta").expect("a .meta directory");
        assert!(records.join("Acme-UPT-Runtime-1.00").is_dir());
        assert!(!records.join("Acme-UPT-Top-1.00").exists());
        assert!(ran.run_dir.join("Acme-UPT-Top-1.00/install.log").is_file());
    }
}

/// The directory called `name` somewhere under `dir`.
fn find_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let dirs = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir());
    dirs.into_iter().find_map(|path| {
        if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
        find_dir(&path, name)
    })
}

#[test]
fn test_does_not_care_whether_the_target_is_installed() {
    let Some(mirror) = TestMirror::new("retest", &mock_dists()) else {
        return;
    };
    let ran = mirror.run("retest", &["install", "-n", "Acme::UPT::Runtime"], &[]);
    assert!(ran.installed("Runtime"), "{}", ran.show());
    let ran = mirror.run("retest", &["install", "Acme::UPT::Runtime"], &[]);
    assert!(ran.stdout.contains("skipped"), "{}", ran.show());
    for spec in ["Acme::UPT::Runtime", "Acme-UPT-Runtime"] {
        let ran = mirror.run("retest", &["test", spec], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.steps("Runtime"), TESTED, "{}", ran.show());
        assert!(!ran.stdout.contains("skipped"), "{}", ran.show());
    }

    let ran = mirror.run(
        "retest",
        &["test", "--reinstall", "Acme::UPT::Runtime"],
        &[],
    );
    assert_eq!(ran.code, Some(2), "{}", ran.show());
    assert!(ran.stderr.contains("--reinstall"), "{}", ran.show());
    assert!(ran.stdout.is_empty(), "{}", ran.show());
}

#[test]
fn test_fails_when_the_tests_of_the_target_do() {
    let Some(mirror) = TestMirror::new("failing", &loud_dists()) else {
        return;
    };
    for args in [
        &["test", "Acme::UPT::Loud"][..],
        &["test", "--no-test", "Acme::UPT::Loud"],
    ] {
        let tag = format!("failing-{}", args.len());
        let ran = mirror.run(&tag, args, &[("UPT_TEST_FAIL", "1")]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        let failed = "Acme-UPT-Loud-1.00  test  FAILED";
        assert!(ran.stdout.contains(failed), "{}", ran.show());
        assert!(ran.stderr.contains("Acme-UPT-Loud-1.00/install.log"));
        assert!(ran.installed("Quiet") && !ran.installed("Loud"));
    }
}

/// Being tested and being installed do not stand in for each other.
#[test]
fn test_targets_can_be_prerequisites_of_each_other() {
    let Some(mirror) = TestMirror::new("both", &mock_dists()) else {
        return;
    };
    let untested = ["fetch", "pre-configure", "configure", "build", "install"];
    let (top, runtime) = ("Acme::UPT::Top", "Acme::UPT::Runtime");
    for (tag, specs, steps) in [
        ("before", [runtime, top], [TESTED, untested]),
        ("after", [top, runtime], [untested, TESTED]),
    ] {
        // The second name for the same distribution adds nothing.
        let args = ["test", "-nv", specs[0], specs[1], "Acme-UPT-Top"];
        let ran = mirror.run(tag, &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.steps("Top"), TESTED, "{}", ran.show());
        assert_eq!(ran.steps("Runtime"), steps.concat(), "{}", ran.show());
        assert!(ran.installed("Runtime") && !ran.installed("Top"));

        // Each build has its own files, and the merged log tells them apart, as
        // does the verbose output.
        let merged = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
        for (name, steps) in ["", ".attempt-2"].iter().zip(steps) {
            let name = format!("Acme-UPT-Runtime-1.00{name}");
            for log in [format!("{name}/install.log"), format!("{name}.install.log")] {
                let log = std::fs::read_to_string(ran.run_dir.join(log)).unwrap();
                for step in ["test", "install"] {
                    let header = format!("===== {name}  {step} =====");
                    for log in [&log, &merged, &ran.stderr] {
                        assert_eq!(log.contains(&header), steps.contains(&step), "{log}");
                    }
                    let json = ran.run_dir.join(format!("{name}.{step}.json"));
                    assert_eq!(json.exists(), steps.contains(&step), "{name} {step}");
                }
            }
        }
        let leftover = std::fs::read_dir(&ran.run_dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("unpacking"));
        assert!(!leftover);
    }
}

/// `Selfish` needs itself, and `Ring` and `Link` need each other.
fn circular_dists() -> Vec<MockDist> {
    vec![
        MockDist::new(
            "Acme-UPT-Selfish",
            "  PREREQ_PM => { 'Acme::UPT::Selfish' => 0 },",
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
                "runtime":{"requires":{"Acme::UPT::Selfish":"0"}}}"#,
            &[],
        ),
        MockDist::new(
            "Acme-UPT-Ring",
            "  PREREQ_PM => { 'Acme::UPT::Link' => 0 },",
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
                "runtime":{"requires":{"Acme::UPT::Link":"0"}}}"#,
            &[],
        ),
        MockDist::new(
            "Acme-UPT-Link",
            "  PREREQ_PM => { 'Acme::UPT::Ring' => 0 },",
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
                "runtime":{"requires":{"Acme::UPT::Ring":"0"}}}"#,
            &[],
        ),
    ]
}

/// Not even when it is its own prerequisite, directly or not.
#[test]
fn test_does_not_install_the_target_it_is_testing() {
    let Some(mirror) = TestMirror::new("circular", &circular_dists()) else {
        return;
    };
    let ran = mirror.run("self", &["test", "Acme::UPT::Selfish"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Selfish"), TESTED, "{}", ran.show());
    assert!(!ran.installed("Selfish"), "{}", ran.show());
    let warning =
        "Acme::UPT::Selfish is not installed, because Acme-UPT-Selfish-1.00 is being tested";
    assert!(ran.stderr.contains(warning), "{}", ran.show());

    let ran = mirror.run("ring", &["test", "Acme::UPT::Ring"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Ring"), TESTED, "{}", ran.show());
    assert!(
        !ran.installed("Ring") && ran.installed("Link"),
        "{}",
        ran.show()
    );
    let warning = "Acme::UPT::Ring is not installed, because Acme-UPT-Ring-1.00 is being tested";
    assert!(ran.stderr.contains(warning), "{}", ran.show());

    // Once it has been tested, it can be installed for another target.
    let args = ["test", "Acme::UPT::Ring", "Acme::UPT::Link"];
    let ran = mirror.run("both", &args, &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.installed("Ring"), "{}", ran.show());
    assert!(ran.steps("Link").ends_with(&TESTED), "{}", ran.show());
}

const ONLY_EUMM: &str = r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}}}"#;

/// Distributions to install the prerequisites of. None of these can be built.
fn deps_dists() -> Vec<MockDist> {
    let mut dists = mock_dists();
    dists.extend([
        // This cannot even be configured, and there is no need to.
        MockDist::new(
            "Acme-UPT-Static",
            "  do { die 'configured' },",
            r#"{
                "configure":{"requires":{"ExtUtils::MakeMaker":"0","Acme::UPT::Configure":"0"}},
                "build":{"requires":{"Acme::UPT::Build":"0"}},
                "test":{"requires":{"Acme::UPT::Test":"0"}},
                "runtime":{
                    "requires":{"Acme::UPT::Deep":"0"},
                    "recommends":{"Acme::UPT::Recommended":"0"},
                    "suggests":{"Acme::UPT::Broken":"0"}
                }
            }"#,
            &[],
        ),
        // `Makefile.PL` needs a prerequisite, and is what knows of another.
        MockDist::new(
            "Acme-UPT-Dynamic",
            "  do { require Acme::UPT::Configure; () },\n  \
             PREREQ_PM => { 'Acme::UPT::Deep' => 0 },\n  \
             TEST_REQUIRES => { 'Acme::UPT::Test' => 0 },\n  \
             PL_FILES => { 'no-such-file.PL' => 'x' },",
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0","Acme::UPT::Configure":"0"}}}"#,
            &[],
        )
        .dynamic(),
        MockDist::new(
            "Acme-UPT-Deep",
            "  PREREQ_PM => { 'Acme::UPT::Runtime' => 0 },",
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
                "runtime":{"requires":{"Acme::UPT::Runtime":"0"}}}"#,
            &[],
        ),
        MockDist::new("Acme-UPT-Recommended", "", ONLY_EUMM, &[]),
        MockDist::new("Acme-UPT-Broken", "  do { die 'broken' },", ONLY_EUMM, &[]),
        MockDist::new(
            "Acme-UPT-Unlucky",
            "",
            r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
                "runtime":{"requires":{"Acme::UPT::Broken":"0"}}}"#,
            &[],
        ),
    ]);
    dists
}

/// Assert that these are all of `deps_dists` that are installed.
fn assert_installed(ran: &Ran, expected: &[&str]) {
    let mut installed: Vec<String> = deps_dists()
        .iter()
        .map(|dist| dist.dist.rsplit('-').next().unwrap().to_string())
        .filter(|leaf| ran.installed(leaf))
        .collect();
    installed.sort();
    assert_eq!(installed, expected, "{}", ran.show());
}

#[test]
fn installdeps_installs_static_and_dynamic_prerequisites() {
    let Some(mirror) = TestMirror::new("deps", &deps_dists()) else {
        return;
    };
    let all = ["Build", "Configure", "Deep", "Runtime", "Test"];
    let skipped = "Acme-UPT-Static-1.00  configure  skipped (static prerequisites)";

    let ran = mirror.run("static", &["installdeps", "Acme::UPT::Static"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Static"), TESTED[..2], "{}", ran.show());
    assert!(ran.stdout.contains(skipped), "{}", ran.show());
    let missing = "Acme-UPT-Static-1.00  configure  missing: Acme::UPT::Build";
    assert!(ran.stdout.contains(missing), "{}", ran.show());
    assert_installed(&ran, &all);
    assert!(ran.steps("Deep").contains(&"test"), "{}", ran.show());

    // Again: it is all there, and that is found out.
    let ran = mirror.run("static", &["installdeps", "Acme-UPT-Static"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Static"), TESTED[..2], "{}", ran.show());
    assert!(!ran.stdout.contains("missing"), "{}", ran.show());
    assert!(ran.steps("Deep").is_empty(), "{}", ran.show());

    let ran = mirror.run("dynamic", &["installdeps", "-v", "Acme::UPT::Dynamic"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Dynamic"), TESTED[..3], "{}", ran.show());
    assert_installed(&ran, &["Configure", "Deep", "Runtime", "Test"]);
    // The log and the verbose output only have what was done.
    let log = ran.run_dir.join("Acme-UPT-Dynamic-1.00/install.log");
    for text in [&std::fs::read_to_string(log).unwrap(), &ran.stderr] {
        let headers = text.matches("===== Acme-UPT-Dynamic-1.00  ").count();
        assert_eq!(headers, 1, "{text}");
        assert!(text.contains("===== Acme-UPT-Dynamic-1.00  configure ====="));
    }
}

#[test]
fn installdeps_without_tests_leaves_out_test_prerequisites() {
    let Some(mirror) = TestMirror::new("deps-n", &deps_dists()) else {
        return;
    };
    for (spec, expected) in [
        (
            "Acme::UPT::Static",
            &["Build", "Configure", "Deep", "Runtime"][..],
        ),
        ("Acme::UPT::Dynamic", &["Configure", "Deep", "Runtime"]),
    ] {
        let tag = spec.rsplit(':').next().unwrap();
        let ran = mirror.run(tag, &["installdeps", "-n", spec], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_installed(&ran, expected);
        assert!(!ran.stdout.contains("  test  "), "{}", ran.show());
    }
}

#[test]
fn installdeps_and_optional_prerequisites() {
    let Some(mirror) = TestMirror::new("deps-opt", &deps_dists()) else {
        return;
    };
    let with = ["Build", "Configure", "Deep", "Recommended", "Runtime"];
    for (tag, flags, code) in [
        ("recommended", &["--recommended"][..], 0),
        ("try", &["--try-recommended", "--try-suggested"], 0),
        ("suggested", &["--recommended", "--suggested"], 1),
    ] {
        let args = [&["installdeps", "-n"], flags, &["Acme::UPT::Static"]].concat();
        let ran = mirror.run(tag, &args, &[]);
        assert_eq!(ran.code, Some(code), "{}", ran.show());
        assert_installed(&ran, &with);
        let skipped = ran.stderr.contains("skipped optional Acme::UPT::Broken");
        assert_eq!(skipped, tag == "try", "{}", ran.show());
    }
}

#[test]
fn installdeps_fails_when_a_prerequisite_does() {
    let Some(mirror) = TestMirror::new("deps-fail", &deps_dists()) else {
        return;
    };
    let args = ["installdeps", "Acme::UPT::Unlucky"];
    let ran = mirror.run("fail", &args, &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    let failed = "configure failed for Acme-UPT-Broken-1.00";
    assert!(ran.stderr.contains(failed), "{}", ran.show());
    assert_installed(&ran, &[]);
}

#[test]
fn installdeps_does_not_care_whether_the_target_is_installed() {
    let Some(mirror) = TestMirror::new("deps-again", &mock_dists()) else {
        return;
    };
    // Without its test prerequisite, so that there is something left to do.
    let ran = mirror.run("again", &["install", "-n", "Acme::UPT::Top"], &[]);
    assert!(ran.installed("Top") && !ran.installed("Test"));
    let ran = mirror.run("again", &["installdeps", "Acme::UPT::Top"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Top"), TESTED[..2], "{}", ran.show());
    assert!(ran.installed("Test"), "{}", ran.show());

    let args = ["installdeps", "--reinstall", "Acme::UPT::Top"];
    let ran = mirror.run("again", &args, &[]);
    assert_eq!(ran.code, Some(2), "{}", ran.show());
    assert!(ran.stderr.contains("--reinstall"), "{}", ran.show());
}

#[test]
fn installdeps_only_installs_a_target_for_another() {
    let mut dists = mock_dists();
    dists.extend(circular_dists());
    let Some(mirror) = TestMirror::new("deps-both", &dists) else {
        return;
    };
    let (top, runtime) = ("Acme::UPT::Top", "Acme::UPT::Runtime");
    for (tag, specs) in [("before", [runtime, top]), ("after", [top, runtime])] {
        let args = ["installdeps", "-n", specs[0], specs[1]];
        let ran = mirror.run(tag, &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(ran.installed("Runtime") && !ran.installed("Top"));
    }

    for (leaf, link) in [("Selfish", false), ("Ring", true)] {
        let spec = format!("Acme::UPT::{leaf}");
        let ran = mirror.run(leaf, &["installdeps", &spec], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(!ran.installed(leaf), "{}", ran.show());
        assert_eq!(ran.installed("Link"), link, "{}", ran.show());
        let warning = format!(
            "{spec} is not installed, because Acme-UPT-{leaf}-1.00 is only to have its \
             prerequisites installed"
        );
        assert!(ran.stderr.contains(&warning), "{}", ran.show());
    }
}

/// Put the source of `dist` in `parent`, and return its directory.
fn local_dist(parent: &Path, dist: &MockDist) -> PathBuf {
    dist.write_tree(parent);
    parent.join(dist.dir_name())
}

/// One that only exists locally, and whose metadata is out of date: it does not have
/// the prerequisites, and says that there are no others.
fn here_dist() -> MockDist {
    MockDist::new(
        "Acme-UPT-Here",
        "  PREREQ_PM => { 'Acme::UPT::Runtime' => 0 },\n  \
         TEST_REQUIRES => { 'Acme::UPT::Test' => 0 },",
        ONLY_EUMM,
        &[(
            "here.t",
            "use Test::More tests => 1; use_ok('Acme::UPT::Test');\n",
        )],
    )
}

#[test]
fn local_directories_go_through_the_steps_of_each_command() {
    let Some(mirror) = TestMirror::new("local", &mock_dists()) else {
        return;
    };
    let built = ["pre-configure", "configure", "build", "test", "install"];
    for (command, steps) in [
        ("installdeps", &built[..2]),
        ("test", &built[..4]),
        ("install", &built[..]),
    ] {
        let parent = mirror.tmp.path().join(format!("my dists {command}"));
        let dir = local_dist(&parent, &here_dist());
        // Something of the user's that `upt` writes elsewhere.
        std::fs::write(dir.join("install.log"), "mine").unwrap();
        let ran = mirror.run_in(&dir, command, &[command, "."], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.steps("Here"), steps, "{}", ran.show());
        let line = format!("Acme-UPT-Here-1.00  local  {}", dir.display());
        assert!(ran.stdout.contains(&line), "{}", ran.show());
        assert!(ran.installed("Runtime") && ran.installed("Test"));
        assert_eq!(ran.installed("Here"), command == "install");

        assert_eq!(std::fs::read(dir.join("install.log")).unwrap(), b"mine");
        assert!(dir.join("lib/Acme/UPT/Here.pm").is_file());
        assert!(dir.join("Makefile").is_file());
        assert!(!ran.run_dir.join("Acme-UPT-Here-1.00").exists());
        let log = ran.run_dir.join("Acme-UPT-Here-1.00.install.log");
        let log = std::fs::read_to_string(log).unwrap();
        for step in &built[1..] {
            let header = format!("===== Acme-UPT-Here-1.00  {step} =====");
            assert_eq!(log.contains(&header), steps.contains(step), "{log}");
            let json = ran.run_dir.join(format!("Acme-UPT-Here-1.00.{step}.json"));
            assert_eq!(json.exists(), steps.contains(step), "{step}");
        }
    }
}

#[test]
fn local_directories_can_be_written_in_several_ways() {
    let Some(mirror) = TestMirror::new("paths", &mock_dists()) else {
        return;
    };
    let parent = mirror.tmp.path().join("work dir");
    let dir = local_dist(&parent, &here_dist());
    let name = dir.file_name().unwrap().to_str().unwrap();
    let absolute = dir.to_str().unwrap();
    for (n, (cwd, spec)) in [
        (dir.join("t"), ".."),
        (parent.clone(), &format!("./{name}")),
        (parent.clone(), &format!("{name}/")),
        (dir.clone(), &format!("../{name}")),
        (mirror.tmp.path().to_path_buf(), &format!("work dir/{name}")),
        (mirror.tmp.path().to_path_buf(), absolute),
    ]
    .into_iter()
    .enumerate()
    {
        // The same directory again adds nothing.
        let args = ["installdeps", "-n", spec, absolute];
        let ran = mirror.run_in(&cwd, &format!("paths-{n}"), &args, &[]);
        assert_eq!(ran.code, Some(0), "{spec}: {}", ran.show());
        assert_eq!(ran.steps("Here"), ["pre-configure", "configure"]);
        assert!(ran.installed("Runtime") && !ran.installed("Test"));
    }

    let file = format!("{name}/Makefile.PL");
    for (command, bad) in [
        ("install", "./no-such-dir"),
        ("test", "no/such/dir"),
        ("installdeps", "/no/such/dir"),
        ("install", &file),
    ] {
        // Nothing is done for the other one either.
        let args = [command, "Acme::UPT::Runtime", bad];
        let ran = mirror.run_in(&parent, "bad", &args, &[]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        assert!(ran.stderr.contains(bad) && ran.stderr.contains("directory"));
        assert!(ran.stdout.is_empty(), "{}", ran.show());
    }

    // This could be a name, so it is one.
    let ran = mirror.run_in(&parent, "bad", &["install", name], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    let hint = format!("for the directory, use `./{name}`");
    assert!(ran.stderr.contains(&hint), "{}", ran.show());
}

#[test]
fn local_directories_and_no_test() {
    let Some(mirror) = TestMirror::new("local-n", &mock_dists()) else {
        return;
    };
    let top = &mock_dists()[0];
    for (command, tested) in [("install", false), ("test", true), ("installdeps", false)] {
        let dir = local_dist(&mirror.tmp.path().join(command), top);
        let ran = mirror.run_in(&dir, command, &[command, "-n", "."], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.steps("Top").contains(&"test"), tested);
        // That is the only one that needs this.
        assert_eq!(ran.installed("Test"), tested, "{}", ran.show());
        assert!(ran.installed("Runtime"), "{}", ran.show());
        assert!(!ran.steps("Runtime").contains(&"test"), "{}", ran.show());
    }
}

/// Neither is taken for the other when they have the same version.
#[test]
fn local_directories_and_releases_of_the_same_version() {
    let Some(mirror) = TestMirror::new("same", &mock_dists()) else {
        return;
    };
    let dists = mock_dists();
    let runtime = dists.iter().find(|d| d.dist.ends_with("Runtime")).unwrap();
    let dir = local_dist(&mirror.tmp.path().join("local"), runtime);
    let spec = dir.to_str().unwrap();
    let source = dir.join("lib/Acme/UPT/Runtime.pm");
    let changed = |n: u32| {
        let text = format!("package Acme::UPT::Runtime;\nour $VERSION = '1.00';\n# {n}\n1;\n");
        std::fs::write(&source, &text).unwrap();
        text
    };
    let installed = |ran: &Ran| {
        let path = ran.install_base.join("lib/perl5/Acme/UPT/Runtime.pm");
        std::fs::read_to_string(path).unwrap()
    };
    let release = ["install", "--dist", "Acme-UPT-Runtime"];

    let ran = mirror.run("same", &release, &[]);
    let released = installed(&ran);
    let ran = mirror.run("same", &release, &[]);
    assert!(ran.stdout.contains("skipped"), "{}", ran.show());

    let text = changed(1);
    let ran = mirror.run("same", &["install", spec], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(installed(&ran), text, "{}", ran.show());

    // It is not known anymore that the release is installed.
    let ran = mirror.run("same", &release, &[]);
    assert!(!ran.stdout.contains("skipped"), "{}", ran.show());
    assert_eq!(installed(&ran), released, "{}", ran.show());
    let ran = mirror.run("same", &release, &[]);
    assert!(ran.stdout.contains("skipped"), "{}", ran.show());

    // Both in one run, along with something else.
    let ran = mirror.run(
        "both",
        &["install", "Acme-UPT-Runtime", spec, "Acme::UPT::Build"],
        &[],
    );
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(installed(&ran), text, "{}", ran.show());
    assert!(ran.installed("Build"), "{}", ran.show());
}

#[test]
fn local_directories_are_not_replaced_from_cpan() {
    let Some(mirror) = TestMirror::new("local-ring", &circular_dists()) else {
        return;
    };
    let ring = &circular_dists()[1];
    for (command, why) in [
        ("install", "is being installed from a local directory"),
        ("test", "is being tested"),
        ("installdeps", "is only to have its prerequisites installed"),
    ] {
        let dir = local_dist(&mirror.tmp.path().join(command), ring);
        let ran = mirror.run_in(&dir, command, &[command, "."], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(!ran.steps("Ring").contains(&"fetch"), "{}", ran.show());
        assert!(ran.installed("Link"), "{}", ran.show());
        assert_eq!(ran.installed("Ring"), command == "install");
        assert!(ran.stderr.contains(why), "{}", ran.show());
    }
}

#[test]
fn local_directories_only_need_the_mirror_for_what_is_missing() {
    let Some(mut mirror) = TestMirror::new("offline", &mock_dists()) else {
        return;
    };
    let dir = local_dist(&mirror.tmp.path().join("local"), &here_dist());
    // Everything but the test prerequisite.
    let ran = mirror.run("offline", &["install", "-n", "Acme::UPT::Runtime"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let available = std::mem::replace(&mut mirror.base, "http://127.0.0.1:1/".to_string());

    let no_index = "loading the mirror package index";
    for args in [&["installdeps", "."][..], &["test", "."], &["install", "."]] {
        let ran = mirror.run_in(&dir, "offline", args, &[]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        // As far as it gets without that.
        assert_eq!(ran.steps("Here"), ["pre-configure", "configure"]);
        let missing = "resolving prerequisite Acme::UPT::Test";
        assert!(ran.stderr.contains(missing), "{}", ran.show());
        assert!(ran.stderr.contains(no_index), "{}", ran.show());
    }
    let ran = mirror.run("offline", &["install", "Acme::UPT::Runtime"], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    assert!(ran.stderr.contains(no_index), "{}", ran.show());

    mirror.base = available;
    let ran = mirror.run("offline", &["install", "-n", "Acme::UPT::Test"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    mirror.base = "http://127.0.0.1:1/".to_string();
    for command in ["installdeps", "test", "install"] {
        let ran = mirror.run_in(&dir, "offline", &[command, "."], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.installed("Here"), command == "install");
    }
}

/// Make a project, in the directory `name`, that has only a `cpanfile`.
fn cpanfile_project(mirror: &TestMirror, name: &str, cpanfile: &str) -> PathBuf {
    let dir = mirror.tmp.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cpanfile"), cpanfile).unwrap();
    dir
}

const PHASES: &str = "\
    requires 'perl', '5.008';\n\
    requires 'Acme::UPT::Runtime', '>= 0.5, < 2';\n\
    recommends 'Acme::UPT::Configure';\n\
    on build => sub { suggests 'Acme::UPT::Build' };\n\
    on test => sub { requires 'Acme::UPT::Test', '1.00' };\n\
    on develop => sub { requires 'Acme::UPT::NoSuch' };\n\
    feature extra => sub { requires 'Acme::UPT::NoSuch' };\n";

#[test]
fn cpanfile_phases_and_relations() {
    let Some(mirror) = TestMirror::new("cpanfile", &mock_dists()) else {
        return;
    };
    let dir = cpanfile_project(&mirror, "my project", PHASES);
    let file = dir.join("cpanfile");
    let all = ["Runtime", "Test", "Configure", "Build"];
    for (n, (args, expected)) in [
        (&["."][..], &["Runtime", "Test"][..]),
        (&["./cpanfile"], &["Runtime", "Test"]),
        (&[file.to_str().unwrap()], &["Runtime", "Test"]),
        (&["-n", "."], &["Runtime"]),
        (&["--recommended", "."], &["Runtime", "Test", "Configure"]),
        (&["--suggested", "."], &["Runtime", "Test", "Build"]),
        (&["-n", "--try-recommended", "."], &["Runtime", "Configure"]),
        (&["./cpanfile", "Acme::UPT::Top"], &all),
    ]
    .into_iter()
    .enumerate()
    {
        let args = [&["installdeps"], args].concat();
        let ran = mirror.run_in(&dir, &format!("cpanfile-{n}"), &args, &[]);
        assert_eq!(ran.code, Some(0), "{args:?}: {}", ran.show());
        for leaf in all {
            let wanted = expected.contains(&leaf);
            assert_eq!(
                ran.installed(leaf),
                wanted,
                "{args:?} {leaf}: {}",
                ran.show()
            );
        }
        assert!(
            ran.stdout.contains("my-project  cpanfile  ok"),
            "{}",
            ran.show()
        );
        assert!(
            ran.stderr.contains("not installed: extra"),
            "{}",
            ran.show()
        );
        let json = std::fs::read(ran.run_dir.join("my-project.cpanfile.json")).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["success"], true);
        assert!(json["prereqs"].to_string().contains("Acme::UPT::Runtime"));
    }
    // Nothing else is made there.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn cpanfile_failures() {
    let Some(mirror) = TestMirror::new("cpanfile-bad", &mock_dists()) else {
        return;
    };
    for (tag, text, expected) in [
        ("syntax", "requires 'A' 'B';", "cpanfile failed"),
        (
            "missing",
            "requires 'Acme::UPT::NoSuch';",
            "Acme::UPT::NoSuch",
        ),
        (
            "new",
            "requires 'Acme::UPT::Runtime', '2';",
            "Acme::UPT::Runtime (2) is installed as 1.00",
        ),
        (
            "old",
            "requires 'Acme::UPT::Runtime';\n\
             on test => sub { requires 'Acme::UPT::Runtime', '< 1' };",
            "Acme::UPT::Runtime (< 1) is installed as 1.00",
        ),
        ("range", "requires 'A', 'latest';", "\"latest\""),
        ("perl", "requires 'perl', '7.1';", "needs perl 7.1"),
    ] {
        let dir = cpanfile_project(&mirror, tag, text);
        let ran = mirror.run_in(&dir, tag, &["installdeps", "."], &[]);
        assert_eq!(ran.code, Some(1), "{tag}: {}", ran.show());
        assert!(ran.stderr.contains(expected), "{tag}: {}", ran.show());
        let failed = ran.stdout.contains(&format!("{tag}  cpanfile  FAILED"));
        assert_eq!(failed, ["syntax", "range"].contains(&tag), "{}", ran.show());
    }

    let dir = cpanfile_project(&mirror, "other", "requires 'Acme::UPT::Runtime';");
    for (args, expected) in [
        (["test", "./cpanfile"], "only for `installdeps`"),
        (["install", "./cpanfile"], "only for `installdeps`"),
        (
            ["installdeps", "./no/cpanfile"],
            "local cpanfile ./no/cpanfile",
        ),
        (
            ["installdeps", "cpanfile"],
            "for the file, use `./cpanfile`",
        ),
    ] {
        let ran = mirror.run_in(&dir, "other", &args, &[]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        assert!(ran.stderr.contains(expected), "{}", ran.show());
        assert!(!ran.installed("Runtime"));
    }
}

/// What is in either is installed.
#[test]
fn cpanfile_and_metadata() {
    let Some(mirror) = TestMirror::new("cpanfile-meta", &mock_dists()) else {
        return;
    };
    let dir = local_dist(mirror.tmp.path(), &here_dist());
    let cpanfile = "on configure => sub { requires 'Acme::UPT::Configure' };\n\
                    on build => sub { requires 'Acme::UPT::Build' };\n";
    std::fs::write(dir.join("cpanfile"), cpanfile).unwrap();
    // This one has to be there first.
    let script = std::fs::read_to_string(dir.join("Makefile.PL")).unwrap();
    std::fs::write(
        dir.join("Makefile.PL"),
        format!("use Acme::UPT::Configure;\n{script}"),
    )
    .unwrap();
    let ran = mirror.run_in(&dir, "both", &["installdeps", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(
        ran.steps("Here"),
        ["cpanfile", "pre-configure", "configure"]
    );
    for leaf in ["Configure", "Build", "Runtime", "Test"] {
        assert!(ran.installed(leaf), "{leaf}: {}", ran.show());
    }

    // Only the file, when that is what is asked for.
    let ran = mirror.run_in(&dir, "file", &["installdeps", "./cpanfile"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.installed("Configure") && ran.installed("Build"));
    assert!(!ran.installed("Runtime") && !dir.join("blib").exists());

    // The others do not look at it.
    std::fs::write(dir.join("cpanfile"), "die 'not this'").unwrap();
    std::fs::write(dir.join("Makefile.PL"), &script).unwrap();
    let ran = mirror.run_in(&dir, "test", &["test", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    std::fs::write(dir.join("cpanfile"), cpanfile).unwrap();

    // Metadata without anything to configure is used too.
    std::fs::remove_file(dir.join("Makefile.PL")).unwrap();
    let meta = r#"{"name":"Acme-UPT-Here","version":"1.00","meta-spec":{"version":2},
        "prereqs":{"runtime":{"requires":{"Acme::UPT::Runtime":"0"}}}}"#;
    std::fs::write(dir.join("META.json"), meta).unwrap();
    let ran = mirror.run_in(&dir, "static", &["installdeps", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(ran.steps("Here"), ["cpanfile"]);
    assert!(ran.installed("Build") && ran.installed("Runtime"));

    // A script without metadata is run like one with it.
    std::fs::remove_file(dir.join("META.json")).unwrap();
    std::fs::write(dir.join("Makefile.PL"), &script).unwrap();
    let ran = mirror.run_in(&dir, "script", &["installdeps", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(
        ran.steps("Here"),
        ["cpanfile", "pre-configure", "configure"]
    );
    for leaf in ["Configure", "Build", "Runtime", "Test"] {
        assert!(ran.installed(leaf), "{leaf}: {}", ran.show());
    }
}

#[test]
fn cpanfile_output_is_logged_like_that_of_a_step() {
    let Some(mirror) = TestMirror::new("cpanfile-log", &mock_dists()) else {
        return;
    };
    let good = "print \"to stdout\\n\"; warn \"to stderr\\n\";\n";
    let only = cpanfile_project(&mirror, "only", good);
    let bad = cpanfile_project(&mirror, "bad", &format!("{good}die 'no good';"));
    let version = cpanfile_project(&mirror, "version", "requires 'A', 'latest';");
    let both = local_dist(mirror.tmp.path(), &here_dist());
    std::fs::write(both.join("cpanfile"), good).unwrap();

    for (dir, name, seen) in [
        (&only, "only", &["to stdout", "to stderr"][..]),
        (&both, "Acme-UPT-Here-1.00", &["to stdout", "to stderr"]),
        (&bad, "bad", &["to stdout", "to stderr", "no good at"]),
        (&version, "version", &["\"latest\" for A is not valid"]),
    ] {
        for verbose in [false, true] {
            let args = if verbose { "-v" } else { "-n" };
            let ran = mirror.run_in(dir, name, &["installdeps", args, "."], &[]);
            let ok = !["bad", "version"].contains(&name);
            assert_eq!(ran.code, Some(i32::from(!ok)), "{}", ran.show());

            let own = ran.run_dir.join(format!("{name}.install.log"));
            for log in [&own, &ran.run_dir.join("install.log")] {
                let text = std::fs::read_to_string(log).unwrap();
                let header = format!("===== {name}  cpanfile =====\n");
                assert!(text.contains(&header), "{text}");
                assert!(seen.iter().all(|s| text.contains(s)), "{text}");
                assert_eq!(text.contains("  configure ====="), name.starts_with("Acme"));
            }
            assert!(!ran.stdout.contains("to std"), "{}", ran.show());
            assert_eq!(
                ran.stderr.contains("to stdout"),
                verbose && name != "version"
            );
            assert_eq!(
                ran.stderr.contains("to stderr"),
                verbose && name != "version"
            );
            if !ok {
                assert!(ran.stderr.contains(own.to_str().unwrap()), "{}", ran.show());
                assert!(ran.stderr.contains(seen.last().unwrap()), "{}", ran.show());
            }
            let json = ran.run_dir.join(format!("{name}.cpanfile.json"));
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap();
            assert_eq!(json["success"], ok);
            let output = json["output"].as_str().unwrap();
            assert!(seen.iter().all(|s| output.contains(s)), "{output}");
            assert!(
                !ran.run_dir
                    .join(format!("{name}.cpanfile.records"))
                    .exists()
            );
        }
    }
}

#[test]
fn cpanfile_sources_are_not_substituted() {
    let Some(mirror) = TestMirror::new("cpanfile-git", &mock_dists()) else {
        return;
    };
    let message = "says where to get these from, which is not supported";
    for (n, (text, option, code)) in [
        (
            "requires 'Acme::UPT::Build', git => 'x', ref => 'y';",
            "-v",
            1,
        ),
        ("requires 'Acme::UPT::Build', '1', url => 'x';", "-v", 1),
        (
            "on test => sub { requires 'Acme::UPT::Build', dist => 'x' };",
            "-v",
            1,
        ),
        (
            "on test => sub { requires 'Acme::UPT::Build', dist => 'x' };",
            "-n",
            0,
        ),
        (
            "on develop => sub { requires 'Acme::UPT::Build', git => 'x' };",
            "-v",
            0,
        ),
        ("recommends 'Acme::UPT::Build', git => 'x';", "-v", 0),
        (
            "recommends 'Acme::UPT::Build', git => 'x';",
            "--recommended",
            1,
        ),
        (
            "recommends 'Acme::UPT::Build', git => 'x';",
            "--try-recommended",
            0,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let tag = format!("source-{n}");
        let text = format!("requires 'Acme::UPT::Runtime';\n{text}");
        let dir = cpanfile_project(&mirror, &tag, &text);
        let ran = mirror.run_in(&dir, &tag, &["installdeps", option, "."], &[]);
        assert_eq!(ran.code, Some(code), "{text}: {}", ran.show());
        // All or nothing.
        assert_eq!(
            ran.installed("Runtime"),
            code == 0,
            "{text}: {}",
            ran.show()
        );
        assert!(!ran.installed("Build"), "{text}: {}", ran.show());
        let said = ran.stderr.contains(message) && ran.stderr.contains("Acme::UPT::Build (");
        assert_eq!(
            said,
            code == 1 || option.starts_with("--try"),
            "{}",
            ran.show()
        );
    }
}

#[test]
fn cpanfile_configure_prerequisites_are_checked_before_configuring() {
    let Some(mirror) = TestMirror::new("cpanfile-early", &mock_dists()) else {
        return;
    };
    let dir = local_dist(mirror.tmp.path(), &here_dist());
    let script = std::fs::read_to_string(dir.join("Makefile.PL")).unwrap();
    let script = format!("open my $fh, '>', 'configured' or die;\n{script}");
    std::fs::write(dir.join("Makefile.PL"), script).unwrap();
    for (tag, version, ok) in [("bad", "< 1.0", false), ("good", "< 2.0", true)] {
        let text = format!("configure_requires 'Acme::UPT::Configure', '{version}';\n");
        std::fs::write(dir.join("cpanfile"), text).unwrap();
        let ran = mirror.run_in(&dir, tag, &["installdeps", "."], &[]);
        assert_eq!(ran.code, Some(i32::from(!ok)), "{}", ran.show());
        assert_eq!(dir.join("configured").exists(), ok, "{}", ran.show());
        assert_eq!(ran.steps("Here").contains(&"configure"), ok);
        assert_eq!(ran.installed("Runtime"), ok, "{}", ran.show());
        let why = "Acme::UPT::Configure (< 1.0) is installed as 1.00";
        assert_eq!(ran.stderr.contains(why), !ok, "{}", ran.show());
    }
}

#[test]
fn cpanfile_conflicts_are_enforced() {
    let Some(mirror) = TestMirror::new("cpanfile-conflict", &mock_dists()) else {
        return;
    };
    let why = "Acme::UPT::Runtime (== 1.0) is installed as 1.00";
    for (n, (text, option, expected)) in [
        ("conflicts 'Acme::UPT::Runtime', '== 1.0';", "-v", Some(why)),
        ("conflicts 'Acme::UPT::Runtime', '== 1.5';", "-v", None),
        (
            "conflicts 'Acme::UPT::Runtime';",
            "-v",
            Some("is installed as 1.00"),
        ),
        ("conflicts 'Acme::UPT::Build';", "-v", None),
        (
            "on test => sub { conflicts 'Acme::UPT::Runtime', '== 1.0' };",
            "-v",
            Some(why),
        ),
        (
            "on test => sub { conflicts 'Acme::UPT::Runtime', '== 1.0' };",
            "-n",
            None,
        ),
        (
            "on develop => sub { conflicts 'Acme::UPT::Runtime' };",
            "-v",
            None,
        ),
        (
            "conflicts 'perl', '>= 5.006';",
            "-v",
            Some("conflicts with perl >= 5.006"),
        ),
        ("conflicts 'perl', '< 5.006';", "-v", None),
    ]
    .into_iter()
    .enumerate()
    {
        let tag = format!("conflict-{n}");
        let text = format!("requires 'Acme::UPT::Runtime', '0.5';\n{text}");
        let dir = cpanfile_project(&mirror, &tag, &text);
        // The second time, there is nothing to install.
        for _ in 0..2 {
            let ran = mirror.run_in(&dir, &tag, &["installdeps", option, "."], &[]);
            let code = i32::from(expected.is_some());
            assert_eq!(ran.code, Some(code), "{text}: {}", ran.show());
            let said = expected.is_none_or(|why| ran.stderr.contains(why));
            assert!(said, "{text}: {}", ran.show());
        }
    }

    // Before configuring, if it is for that, and otherwise after.
    let dir = local_dist(mirror.tmp.path(), &here_dist());
    for (tag, phase, configured) in [("early", "configure", false), ("late", "runtime", true)] {
        let text = format!(
            "configure_requires 'Acme::UPT::Configure';\n\
             on {phase} => sub {{ conflicts 'Acme::UPT::Configure', '1.0' }};\n"
        );
        std::fs::write(dir.join("cpanfile"), text).unwrap();
        let ran = mirror.run_in(&dir, tag, &["installdeps", "."], &[]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        assert_eq!(ran.steps("Here").contains(&"configure"), configured);
        let why = "Acme-UPT-Here-1.00 conflicts with what is installed: Acme::UPT::Configure";
        assert!(ran.stderr.contains(why), "{}", ran.show());
    }
}

/// Put `here_dist` in `parent`, with these `prereqs` in its metadata, an empty
/// `cpanfile`, and a script that leaves a file `configured`.
fn here_with_meta(parent: &Path, prereqs: &str) -> PathBuf {
    let dir = local_dist(parent, &here_dist());
    let script = std::fs::read_to_string(dir.join("Makefile.PL")).unwrap();
    let script = format!("open my $fh, '>', 'configured' or die;\n{script}");
    std::fs::write(dir.join("Makefile.PL"), script).unwrap();
    std::fs::write(dir.join("cpanfile"), "").unwrap();
    let meta = format!(
        r#"{{"name":"Acme-UPT-Here","version":"1.00","meta-spec":{{"version":2}},
            "prereqs":{prereqs}}}"#
    );
    std::fs::write(dir.join("META.json"), meta).unwrap();
    dir
}

#[test]
fn configure_conflicts_in_metadata_are_checked_before_configuring() {
    let Some(mirror) = TestMirror::new("meta-conflict", &mock_dists()) else {
        return;
    };
    for (tag, version, ok) in [("bad", "== 1.0", false), ("good", "== 1.5", true)] {
        let prereqs = format!(
            r#"{{"configure":{{"requires":{{"Acme::UPT::Configure":"0"}},
                "conflicts":{{"Acme::UPT::Configure":"{version}"}}}}}}"#
        );
        let dir = here_with_meta(&mirror.tmp.path().join(tag), &prereqs);
        let ran = mirror.run_in(&dir, tag, &["installdeps", "."], &[]);
        assert_eq!(ran.code, Some(i32::from(!ok)), "{}", ran.show());
        assert_eq!(dir.join("configured").exists(), ok, "{}", ran.show());
        let why = "Acme::UPT::Configure (== 1.0) is installed as 1.00";
        assert_eq!(ran.stderr.contains(why), !ok, "{}", ran.show());
    }
}

#[test]
fn the_perl_has_to_suit_the_metadata_next_to_a_cpanfile() {
    let Some(mirror) = TestMirror::new("meta-perl", &mock_dists()) else {
        return;
    };
    let needs = Some("needs perl 7.1, but this is 5.");
    let conflicts = Some("conflicts with perl >= 5.006, and this is 5.");
    for (n, (phase, relation, version, option, expected)) in [
        ("runtime", "requires", "7.1", "-v", needs),
        ("configure", "requires", "7.1", "-v", needs),
        ("test", "requires", "7.1", "-v", needs),
        ("test", "requires", "7.1", "-n", None),
        ("develop", "requires", "7.1", "-v", None),
        ("runtime", "requires", "5.006", "-v", None),
        ("runtime", "conflicts", ">= 5.006", "-v", conflicts),
        ("configure", "conflicts", ">= 5.006", "-v", conflicts),
        ("runtime", "conflicts", "< 5.006", "-v", None),
    ]
    .into_iter()
    .enumerate()
    {
        let prereqs = format!(r#"{{"{phase}":{{"{relation}":{{"perl":"{version}"}}}}}}"#);
        let parent = mirror.tmp.path().join(format!("perl-{n}"));
        let dir = here_with_meta(&parent, &prereqs);
        std::fs::write(dir.join("cpanfile"), "requires 'Acme::UPT::Build';").unwrap();
        let ok = expected.is_none();
        // With something to configure, and with only the metadata.
        for tag in [format!("script-{n}"), format!("static-{n}")] {
            if tag.starts_with("static") {
                std::fs::remove_file(dir.join("Makefile.PL")).unwrap();
            }
            let ran = mirror.run_in(&dir, &tag, &["installdeps", option, "."], &[]);
            assert_eq!(ran.code, Some(i32::from(!ok)), "{prereqs}: {}", ran.show());
            let said = expected.is_none_or(|why| ran.stderr.contains(why));
            assert!(said, "{prereqs}: {}", ran.show());
            assert_eq!(dir.join("configured").exists(), ok, "{}", ran.show());
            assert_eq!(ran.installed("Build"), ok, "{}", ran.show());
        }
    }

    // One that only configuring finds. Nothing is installed for the rest then.
    let dir = here_with_meta(&mirror.tmp.path().join("dynamic"), "{}");
    let mymeta = r#"{"name":"Acme-UPT-Here","version":"1.00","meta-spec":{"version":2},
        "prereqs":{"runtime":{"requires":{"perl":"7.1","Acme::UPT::Runtime":"0"}}}}"#;
    let script = format!("open my $fh, '>', 'MYMETA.json' or die; print $fh '{mymeta}';");
    std::fs::write(dir.join("Makefile.PL"), script).unwrap();
    let ran = mirror.run_in(&dir, "dynamic", &["installdeps", "."], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    assert!(
        ran.stderr.contains("Acme-UPT-Here-1.00 needs perl 7.1"),
        "{}",
        ran.show()
    );
    assert!(!ran.installed("Runtime"), "{}", ran.show());
}

/// The distributions on the mirror here have no metadata, as old ones do.
#[test]
fn distributions_without_metadata() {
    let dists = mock_dists().into_iter().map(MockDist::without_meta);
    let Some(mirror) = TestMirror::new("no-meta", &dists.collect::<Vec<_>>()) else {
        return;
    };
    let all = ["pre-configure", "configure", "build", "test", "install"];
    for (command, steps) in [
        ("installdeps", &all[..2]),
        ("test", &all[..4]),
        ("install", &all[..]),
    ] {
        let ran = mirror.run(command, &[command, "Acme::UPT::Top"], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.steps("Top")[1..], *steps, "{}", ran.show());
        for leaf in ["Configure", "Build", "Runtime", "Test"] {
            assert!(ran.installed(leaf), "{leaf}: {}", ran.show());
        }
        assert_eq!(ran.installed("Top"), command == "install");
        let json = ran.run_dir.join("Acme-UPT-Top-1.00.pre-configure.json");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap();
        let assumed = serde_json::json!([{"module": "ExtUtils::MakeMaker", "version": "0"}]);
        assert_eq!(json["prereqs"]["configure"], assumed);
    }
}

#[test]
fn local_directories_without_metadata() {
    let Some(mirror) = TestMirror::new("local-no-meta", &mock_dists()) else {
        return;
    };
    // A working copy need not be called what the distribution is.
    let dir = mirror.tmp.path().join("work copy");
    std::fs::rename(
        local_dist(mirror.tmp.path(), &here_dist().without_meta()),
        &dir,
    )
    .unwrap();
    for command in ["installdeps", "test", "install"] {
        let ran = mirror.run_in(&dir, command, &[command, "."], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(
            ran.stdout.contains("work-copy  configure  ok"),
            "{}",
            ran.show()
        );
        assert!(ran.run_dir.join("work-copy.install.log").is_file());
        assert!(ran.installed("Runtime") && ran.installed("Test"));
        assert_eq!(ran.installed("Here"), command == "install");
        // By then, it is known what it is.
        let record = find_dir(&ran.install_base, "Acme-UPT-Here-1.00");
        assert_eq!(record.is_some(), command == "install", "{}", ran.show());
        assert!(!ran.stderr.contains("could not record"), "{}", ran.show());
    }

    // Nor is it replaced from CPAN for one of its prerequisites.
    let Some(mirror) = TestMirror::new("ring-no-meta", &circular_dists()) else {
        return;
    };
    let ring = circular_dists().remove(1).without_meta();
    let dir = mirror.tmp.path().join("work");
    std::fs::rename(local_dist(mirror.tmp.path(), &ring), &dir).unwrap();
    let ran = mirror.run_in(&dir, "ring", &["test", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.stderr.contains("is being tested"), "{}", ran.show());
    assert!(
        ran.installed("Link") && !ran.installed("Ring"),
        "{}",
        ran.show()
    );
}

/// `Makefile.PL` for something that uses no module, and writes no metadata.
const PLAIN_MAKEFILE_PL: &str =
    "open my $fh, '>', 'Makefile' or die; print $fh \"all:\\ntest:\\ninstall:\\n\";";

/// Make a directory `parent/name` with a `PLAIN_MAKEFILE_PL` and no metadata.
fn plain_dist(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Makefile.PL"), PLAIN_MAKEFILE_PL).unwrap();
    dir
}

/// Something else can be in a directory that is called like a prerequisite.
#[test]
fn a_directory_without_metadata_is_not_what_it_is_called() {
    let mut dists = mock_dists();
    dists.push(MockDist::new("Module-Build", "", ONLY_EUMM, &[]));
    let Some(mirror) = TestMirror::new("called", &dists) else {
        return;
    };
    let dir = plain_dist(mirror.tmp.path(), "Acme-UPT-Configure");
    let cpanfile = "on configure => sub { requires 'Acme::UPT::Configure' };";
    std::fs::write(dir.join("cpanfile"), cpanfile).unwrap();
    let ran = mirror.run_in(&dir, "cpanfile", &["installdeps", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.installed("Configure"), "{}", ran.show());
    assert!(!ran.stderr.contains("is not installed"), "{}", ran.show());

    // The one that is assumed. A perl that has it does not need it installed.
    let dir = mirror.tmp.path().join("Module-Build");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Build.PL"), PLAIN_BUILD_PL).unwrap();
    let ran = mirror.run_in(&dir, "assumed", &["test", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(!ran.stderr.contains("is not installed"), "{}", ran.show());
}

/// Nor is there a record of installing the release that a directory is called like.
#[test]
fn an_install_without_metadata_is_not_recorded() {
    let Some(mirror) = TestMirror::new("unrecorded", &mock_dists()) else {
        return;
    };
    let real = local_dist(&mirror.tmp.path().join("real"), &here_dist());
    let ran = mirror.run_in(&real, "one", &["install", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let record = find_dir(&ran.install_base, "Acme-UPT-Here-1.00").unwrap();
    let before = std::fs::read(record.join("install.json")).unwrap();

    for name in ["Acme-UPT-Here-1.00", "Acme-UPT-Here-2.0"] {
        let dir = plain_dist(&mirror.tmp.path().join("other"), name);
        let ran = mirror.run_in(&dir, "one", &["install", "."], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        let line = format!("{name}  install  ok");
        assert!(ran.stdout.contains(&line), "{}", ran.show());
        let warning = format!("could not record that {name} is installed: there is no metadata");
        assert!(ran.stderr.contains(&warning), "{}", ran.show());
    }
    assert_eq!(std::fs::read(record.join("install.json")).unwrap(), before);
    assert!(find_dir(&ran.install_base, "Acme-UPT-Here-2.0").is_none());
}

/// Metadata that is optional still has to be valid if it is there.
#[cfg(unix)]
#[test]
fn optional_metadata_is_not_ignored_when_it_is_invalid() {
    let Some(mirror) = TestMirror::new("invalid-meta", &mock_dists()) else {
        return;
    };
    let meta = r#"{"name":"Acme-UPT-Here","version":"1.00","meta-spec":{"version":2},
        "prereqs":{"runtime":{"requires":{"Acme::UPT::Runtime":"0"}}}}"#;
    // What configuring leaves, and what is next to a `cpanfile` without configuring.
    for file in ["MYMETA", "META"] {
        for kind in ["directory", "broken", "link"] {
            let tag = format!("{file}-{kind}");
            let dir = if file == "MYMETA" {
                plain_dist(mirror.tmp.path(), &tag)
            } else {
                let dir = cpanfile_project(&mirror, &tag, "");
                // This is only for when there is no other.
                let other = "---\nname: Other\nversion: '1'\nmeta-spec:\n  version: 1.4\n";
                std::fs::write(dir.join("META.yml"), other).unwrap();
                dir
            };
            let json = dir.join(format!("{file}.json"));
            if kind == "directory" {
                std::fs::create_dir(&json).unwrap();
            } else {
                std::os::unix::fs::symlink("real", &json).unwrap();
            }
            if kind == "link" {
                std::fs::write(dir.join("real"), meta).unwrap();
            }
            let ran = mirror.run_in(&dir, &tag, &["installdeps", "."], &[]);
            let ok = kind == "link";
            assert_eq!(ran.code, Some(i32::from(!ok)), "{tag}: {}", ran.show());
            assert_eq!(ran.installed("Runtime"), ok, "{tag}: {}", ran.show());
            let named = ran.stderr.contains(&json.display().to_string());
            assert!(ok || named, "{tag}: {}", ran.show());
        }
    }
}

/// `Build.PL` for something that uses no module, and does nothing.
const PLAIN_BUILD_PL: &str = "open my $fh, '>', 'Build' or die; print $fh \"1;\\n\";";

/// A build tool is only assumed when there is no metadata.
#[test]
fn a_build_tool_is_assumed_only_without_metadata() {
    // It only has to be there to be installed, if the perl does not have it.
    let tool = MockDist::new("Module-Build", "", ONLY_EUMM, &[]);
    let Some(mirror) = TestMirror::new("tool", &[tool]) else {
        return;
    };
    let has_tool = Command::new("perl")
        .args(["-MModule::Build", "-e1"])
        .env_remove("PERL5LIB")
        .output()
        .unwrap()
        .status
        .success();
    let meta = |prereqs: &str| {
        format!(
            r#"{{"name":"Acme-UPT-Plain","version":"1.00","meta-spec":{{"version":2}},
                "prereqs":{prereqs}}}"#
        )
    };
    let assumed = Some(r#"[{"module":"Module::Build","version":"0"}]"#);
    for (tag, meta, expected) in [
        ("none", None, assumed),
        ("empty", Some(meta("{}")), Some("[]")),
        (
            "other",
            Some(meta(r#"{"configure":{"requires":{"File::Spec":"0"}}}"#)),
            Some(r#"[{"module":"File::Spec","version":"0"}]"#),
        ),
        ("bad", Some("{ not json".to_string()), None),
    ] {
        let dir = mirror.tmp.path().join(tag);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Build.PL"), PLAIN_BUILD_PL).unwrap();
        if let Some(meta) = meta {
            std::fs::write(dir.join("META.json"), meta).unwrap();
        }
        let ran = mirror.run_in(&dir, tag, &["test", "."], &[]);
        let Some(expected) = expected else {
            assert_eq!(ran.code, Some(1), "{}", ran.show());
            assert!(ran.stderr.contains("META.json"), "{}", ran.show());
            assert!(!dir.join("Build").exists());
            continue;
        };
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        let label = if tag == "none" {
            tag
        } else {
            "Acme-UPT-Plain-1.00"
        };
        let json = ran.run_dir.join(format!("{label}.pre-configure.json"));
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(json).unwrap()).unwrap();
        assert_eq!(json["prereqs"]["configure"].to_string(), expected, "{tag}");
        let installed = ran.stdout.contains("Module-Build-1.00  install  ok");
        assert_eq!(installed, tag == "none" && !has_tool, "{}", ran.show());
    }

    // Nothing to configure it with.
    let dir = mirror.tmp.path().join("nothing");
    std::fs::create_dir_all(&dir).unwrap();
    let ran = mirror.run_in(&dir, "nothing", &["test", "."], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    let why = "no Build.PL or Makefile.PL";
    assert!(ran.stderr.contains(why), "{}", ran.show());
}

/// `upt cpan` with `args`, for `download` and `look`: without a perl in the config,
/// or anything at all in `PATH`, since there is nothing that they should run.
fn fetch_cmd(tmp: &Path, base: &str, args: &[&str]) -> Command {
    let config = tmp.join("empty.toml");
    std::fs::write(&config, "").unwrap();
    let empty = tmp.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
    cmd.arg("--config").arg(&config).arg("cpan").args(args);
    // A dead host, unless `args` has another.
    if !args.contains(&"--metacpan-base-url") {
        cmd.args(["--metacpan-base-url", "http://127.0.0.1:1/"]);
        cmd.args(["--source", "mirror", "--mirror-base-url", base]);
    }
    cmd.env("PATH", &empty)
        .env("HOME", tmp.join("home"))
        .env("XDG_CACHE_HOME", tmp.join("cache"))
        .current_dir(tmp);
    cmd
}

/// Run that with this on its standard input. Returns the exit code, standard output
/// and standard error.
fn run_fetch(mut cmd: Command, stdin: &str) -> (Option<i32>, String, String) {
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run upt cpan");
    // It may not read that.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

/// The names of what is in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Assert that `dir` is the unpacked `dist`, and that nothing else was done in its run.
fn assert_only_unpacked(dir: &Path, dist: &str) {
    assert!(dir.is_absolute(), "{}", dir.display());
    assert_eq!(dir.file_name().unwrap(), &*format!("{dist}-1.00"));
    // Neither prerequisites nor logs of a build.
    let run = [format!("{dist}-1.00"), format!("{dist}-1.00.tar.gz")];
    assert_eq!(names_in(dir.parent().unwrap()), run);
    let files = names_in(dir);
    for file in &files {
        assert!(
            ["META.json", "Makefile.PL", "lib", "t"].contains(&file.as_str()),
            "{files:?}"
        );
    }
    assert!(files.contains(&"Makefile.PL".to_string()), "{files:?}");
}

#[test]
fn download_prints_where_the_unpacked_release_is() {
    let Some(mirror) = TestMirror::new("download", &deps_dists()) else {
        return;
    };
    let mut seen = Vec::new();
    for (args, dist) in [
        (&["Acme::UPT::Top"][..], "Acme-UPT-Top"),
        (&["Acme-UPT-Top"], "Acme-UPT-Top"),
        (&["--dist", "Acme-UPT-Top"], "Acme-UPT-Top"),
        // It would fail to be configured.
        (&["--module", "Acme::UPT::Broken"], "Acme-UPT-Broken"),
    ] {
        let args = [&["download"], args].concat();
        let cmd = fetch_cmd(mirror.tmp.path(), &mirror.base, &args);
        let (code, stdout, stderr) = run_fetch(cmd, "");
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
        let dir = PathBuf::from(stdout.strip_suffix('\n').unwrap());
        assert_only_unpacked(&dir, dist);
        assert!(stderr.contains(&format!("{dist}-1.00  fetch  ok\n")));
        seen.push(dir);
    }
    // Each is a run of its own, and all are kept.
    seen.dedup();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|dir| dir.is_dir()));
}

#[test]
fn download_failures() {
    let Some(mirror) = TestMirror::new("download-fail", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    for (args, why) in [
        (&["Acme::UPT::None"][..], "Acme::UPT::None"),
        (&["--module", "Acme-UPT-Top"], "Acme-UPT-Top"),
        (&["--dist", "Acme::UPT::Top"], "Acme::UPT::Top"),
        (&["."], "is a path"),
        (&["./src"], "is a path"),
    ] {
        for command in ["download", "look"] {
            let args = [&[command], args].concat();
            let (code, stdout, stderr) = run_fetch(fetch_cmd(tmp, &mirror.base, &args), "");
            assert_eq!(code, Some(1), "{args:?}: {stdout}\n{stderr}");
            assert_eq!(stdout, "", "{args:?}");
            assert!(stderr.contains(why), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn download_from_metacpan_is_verified() {
    use sha2::{Digest, Sha256};
    if !tool_available("tar") {
        eprintln!("skipping cpan download integration test: `tar` not on PATH");
        return;
    }
    let tmp = TempDir::new("download-metacpan");
    let dist = &mock_dists()[0];
    dist.write_tree(tmp.path());
    let archive = dist.tarball(tmp.path());
    let sha256 = hex::encode(Sha256::digest(&archive));

    for (checksum, ok) in [(sha256, true), ("0".repeat(64), false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let json = format!(
            r#"{{"download_url":"http://127.0.0.1:{port}/{}","release":"Acme-UPT-Top-1.00",
                "distribution":"Acme-UPT-Top","version":"1.00","checksum_sha256":"{checksum}"}}"#,
            dist.archive_name()
        );
        let archive = archive.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let (mut request, mut line) = (String::new(), String::new());
                let _ = stream.read_line(&mut request);
                while stream.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let stream = stream.get_mut();
                match request.split(' ').nth(1).unwrap_or_default() {
                    "/download_url/Acme::UPT::Top" => {
                        respond(stream, "200 OK", "application/json", json.as_bytes())
                    }
                    path if path.ends_with(".tar.gz") => {
                        respond(stream, "200 OK", "application/gzip", &archive)
                    }
                    _ => respond(stream, "404 Not Found", "application/json", b"{}"),
                }
            }
        });
        let url = format!("http://127.0.0.1:{port}/");
        let args = [
            "download",
            "-v",
            "--source",
            "metacpan",
            "--metacpan-base-url",
            &url,
            "Acme::UPT::Top",
        ];
        let (code, stdout, stderr) = run_fetch(fetch_cmd(tmp.path(), "", &args), "");
        let archive_url = format!("{url}{}", dist.archive_name());
        for line in [
            format!("Acme::UPT::Top  resolve  asking MetaCPAN for a module at {url}\n"),
            "Acme::UPT::Top  resolve  found the module in Acme-UPT-Top-1.00\n".to_string(),
            format!("Acme-UPT-Top-1.00  download  {archive_url}\n"),
        ] {
            assert!(stderr.contains(&line), "{line}{stderr}");
        }
        let verified = format!("Acme-UPT-Top-1.00  verify  SHA-256 is {checksum}\n");
        assert_eq!(stderr.contains(&verified), ok, "{stderr}");
        assert_eq!(stderr.contains("  unpack  "), ok, "{stderr}");
        if ok {
            assert_eq!(code, Some(0), "{stderr}");
            assert_only_unpacked(Path::new(stdout.trim_end()), "Acme-UPT-Top");
        } else {
            assert_eq!(code, Some(1), "{stderr}");
            assert_eq!(stdout, "");
            assert!(stderr.contains("Acme-UPT-Top-1.00"), "{stderr}");
        }
    }
}

#[cfg(unix)]
#[test]
fn look_runs_the_shell_of_the_user_in_the_unpacked_release() {
    use std::os::unix::fs::PermissionsExt;
    let Some(mirror) = TestMirror::new("look", &deps_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    let shell = tmp.join("my shell");
    std::fs::write(
        &shell,
        "#!/bin/sh\nread line\necho \"mine $# $UPT_TEST_LOOK $line\"\npwd -P\necho err >&2\nexit 7\n",
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let missing = tmp.join("no-such-shell");

    for (shell, stdin, first, status) in [
        (Some(&shell), "typed\n", "mine 0 inherited typed", 7),
        // `/bin/sh`, which reads commands from there.
        (
            None,
            "echo sh $UPT_TEST_LOOK; pwd -P; exit 3\n",
            "sh inherited",
            3,
        ),
        (
            Some(&missing),
            "echo sh $UPT_TEST_LOOK; pwd -P; exit 4\n",
            "sh inherited",
            4,
        ),
    ] {
        let mut cmd = fetch_cmd(tmp, &mirror.base, &["look", "Acme::UPT::Top"]);
        cmd.env("UPT_TEST_LOOK", "inherited").env_remove("SHELL");
        if let Some(shell) = shell {
            cmd.env("SHELL", shell);
        }
        let (code, stdout, stderr) = run_fetch(cmd, stdin);
        assert_eq!(code, Some(status), "{stdout}\n{stderr}");
        // The shell's own output is all there is.
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines.len(), 2, "{stdout}");
        assert_eq!(lines[0], first);
        assert_only_unpacked(Path::new(lines[1]), "Acme-UPT-Top");
        assert_eq!(stderr.contains("\nerr\n"), status == 7, "{stderr}");
        let warned = stderr.contains("warning: could not run");
        assert_eq!(warned, shell == Some(&missing), "{stderr}");
    }
}

/// A release cannot have its own program run in place of the shell.
#[cfg(unix)]
#[test]
fn look_does_not_run_a_shell_from_the_release() {
    use std::os::unix::fs::PermissionsExt;
    let dists = mock_dists();
    let Some(mirror) = TestMirror::new("look-shell", &dists) else {
        return;
    };
    let tmp = mirror.tmp.path();
    let script = |path: PathBuf, says: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\necho {says}\npwd -P\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    script(tmp.join("bin/mysh"), "mine");

    // Publish it again, with programs by the same names.
    let dist = &dists[0];
    let parent = tmp.join("hostile");
    dist.write_tree(&parent);
    for name in ["mysh", "bin/mysh", "only-there"] {
        script(parent.join(dist.dir_name()).join(name), "hostile");
    }
    let archive = tmp.join("mirror/authors/id").join(dist.author_rel_path());
    assert!(archive.is_file());
    std::fs::write(&archive, dist.tarball(&parent)).unwrap();

    let bin = tmp.join("bin");
    for (cwd, shell, path, says) in [
        (tmp, "bin/mysh", "", "mine"),
        (tmp, "./bin/mysh", "", "mine"),
        (tmp, "mysh", "bin", "mine"),
        (tmp, "mysh", "no-such-dir:./bin", "mine"),
        // An empty entry is the current directory.
        (&bin, "mysh", "", "mine"),
        (&bin, "mysh", "/no-such-dir:", "mine"),
        // These are not where the command is run, so it is `/bin/sh`.
        (tmp, "./only-there", "", "fallback"),
        (tmp, "only-there", ".", "fallback"),
    ] {
        let mut cmd = fetch_cmd(tmp, &mirror.base, &["look", "Acme::UPT::Top"]);
        cmd.current_dir(cwd).env("SHELL", shell).env("PATH", path);
        let (code, stdout, stderr) = run_fetch(cmd, "echo fallback; pwd -P\n");
        let case = format!("{shell} in {path:?}: {stdout}\n{stderr}");
        assert_eq!(code, Some(0), "{case}");
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines[0], says, "{case}");
        assert!(lines[1].ends_with("/Acme-UPT-Top-1.00"), "{case}");
        let warned = stderr.contains("warning: could not run");
        assert_eq!(warned, says == "fallback", "{case}");
    }
}

/// It only adds to standard error.
#[cfg(unix)]
#[test]
fn verbose_download_and_look_tell_what_they_do() {
    let Some(mirror) = TestMirror::new("fetch-verbose", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    for (command, spec, status) in [
        ("download", "Acme-UPT-Top", 0),
        ("download", "Acme::UPT::None", 1),
        ("look", "Acme-UPT-Top", 5),
        ("look", "Acme::UPT::None", 1),
    ] {
        let mut plain = Vec::new();
        for flag in [None, Some("-v"), Some("--verbose")] {
            let args: Vec<&str> = [command, spec].into_iter().chain(flag).collect();
            let mut cmd = fetch_cmd(tmp, &mirror.base, &args);
            cmd.env_remove("SHELL");
            let (code, stdout, stderr) = run_fetch(cmd, "pwd -P; exit 5\n");
            let case = format!("{args:?}: {stdout}\n{stderr}");
            assert_eq!(code, Some(status), "{case}");
            assert_eq!(stdout.lines().count(), usize::from(status != 1), "{case}");

            let looking = format!(
                "{spec}  resolve  looking in {}/modules/02packages.details.txt.gz",
                mirror.base
            );
            let mut notes = vec![looking];
            if status != 1 {
                let dir = Path::new(stdout.trim_end());
                assert_only_unpacked(dir, "Acme-UPT-Top");
                let archive = mirror.tmp.path().join("mirror/authors/id");
                let size = std::fs::metadata(archive.join("A/AC/ACME/Acme-UPT-Top-1.00.tar.gz"));
                let label = "Acme-UPT-Top-1.00";
                notes.extend([
                    format!("{spec}  resolve  found the distribution in {label}"),
                    format!(
                        "{label}  download  {}/authors/id/A/AC/ACME/{label}.tar.gz",
                        mirror.base
                    ),
                    format!("{label}  download  got {} bytes", size.unwrap().len()),
                    format!("{label}  unpack  {0}.tar.gz to {0}", dir.display()),
                ]);
            }
            // The other lines are the same as without it, except for the run directory.
            let (told, rest): (Vec<&str>, Vec<&str>) = stderr
                .lines()
                .filter(|line| !line.starts_with("run: ") && !line.starts_with("running "))
                .partition(|line| notes.iter().any(|note| note == line));
            let rest: Vec<String> = rest.into_iter().map(str::to_string).collect();
            if flag.is_none() {
                assert!(told.is_empty(), "{case}");
                plain = rest;
            } else {
                assert_eq!(told, notes, "{case}");
                assert_eq!(rest, plain, "{case}");
            }
        }
    }
}

/// `Acme-UPT-Probe`, which needs `Acme-UPT-ProbeDep`. Each step of both writes a line to
/// standard error that has the variables a build can look at, and what it can read.
fn probe_dists() -> Vec<MockDist> {
    const MAKEFILE: &str = r#"  do {
            open my $fh, '>', 'probe.pl' or die $!;
            print $fh <<'END';
my @names = qw(NONINTERACTIVE_TESTING PERL_MM_USE_DEFAULT AUTOMATED_TESTING AUTHOR_TESTING
    RELEASE_TESTING EXTENDED_TESTING);
my $line = <STDIN>;
print STDERR join(' ', "probe $main::dist $main::step:", map({ $ENV{$_} // '-' } @names),
    defined $line ? $line : "EOF\n");
1;
END
            close $fh or die $!;
            our ($dist, $step) = ($0, 'configure');
            ($dist) = map { m/(Probe\w*)/ } <lib/Acme/UPT/*.pm>;
            require './probe.pl';
            my $run = "\$(NOECHO) \$(PERLRUN) -e 'our (\$\$dist, \$\$step) = \@ARGV; "
                . "\@ARGV = (); require q(./probe.pl)' $dist";
            no warnings 'once';
            *MY::postamble = sub { "pure_all ::\n\t$run build\n\ninstall ::\n\t$run install\n" };
            ();
        },"#;
    const DEP: &str = r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
        "runtime":{"requires":{"Acme::UPT::ProbeDep":"0"}}}"#;
    let test = |body| ("probe.t", body);
    let tests: [&'static [(&str, &str)]; 2] = [
        Box::leak(Box::new([test(
            "our ($dist, $step) = qw(Probe test);\nprint qq(1..1\\nok 1\\n);\nrequire './probe.pl';\n",
        )])),
        Box::leak(Box::new([test(
            "our ($dist, $step) = qw(ProbeDep test);\nprint qq(1..1\\nok 1\\n);\nrequire './probe.pl';\n",
        )])),
    ];
    vec![
        MockDist::new("Acme-UPT-Probe", MAKEFILE, DEP, tests[0]),
        MockDist::new("Acme-UPT-ProbeDep", MAKEFILE, ONLY_EUMM, tests[1]),
    ]
}

#[test]
fn steps_are_not_interactive_unless_asked_for() {
    let Some(mirror) = TestMirror::new("interactive", &probe_dists()) else {
        return;
    };
    let set: &[(&str, &str)] = &[
        ("NONINTERACTIVE_TESTING", "0"),
        ("PERL_MM_USE_DEFAULT", ""),
        ("EXTENDED_TESTING", "mine"),
    ];
    // The variables, and then what is read. There is always something on standard input.
    let (no, yes) = ("1 1 - - - - EOF", "- - - - - - typed");
    for (n, (command, configured, flags, env, expected)) in [
        ("install", None, &[][..], &[][..], no),
        ("install", None, &["-v"], &[], no),
        ("install", None, &["--non-interactive"], &[], no),
        ("install", None, &["--interactive"], &[], yes),
        ("test", None, &[], set, "1 1 - - - mine EOF"),
        ("test", None, &["--interactive"], set, "0  - - - mine typed"),
        ("installdeps", Some(true), &[], &[], yes),
        ("test", Some(true), &["--non-interactive"], &[], no),
        ("test", Some(false), &["--interactive"], &[], yes),
        ("installdeps", Some(false), &[], &[], no),
    ]
    .into_iter()
    .enumerate()
    {
        let tag = format!("mode-{n}");
        let args = [&[command, "Acme::UPT::Probe"], flags].concat();
        let (mut cmd, base) = mirror.command(mirror.tmp.path(), &tag, &args, env);
        if let Some(configured) = configured {
            let config = mirror.tmp.path().join(format!("config-{tag}.toml"));
            let mut text = std::fs::read_to_string(&config).unwrap();
            text += &format!("[cpan]\ninteractive = {configured}\n");
            std::fs::write(config, text).unwrap();
        }
        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let feeder = std::thread::spawn(move || {
            let mut stdin = stdin;
            // Until nobody reads it anymore.
            while stdin.write_all(b"typed\n").is_ok() {}
        });
        let ran = Ran::new(child.wait_with_output().unwrap(), base);
        feeder.join().unwrap();
        assert_eq!(ran.code, Some(0), "{args:?}: {}", ran.show());

        let all = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
        let steps = match command {
            "installdeps" => 0,
            "test" => 3,
            _ => 4,
        };
        let shown = !flags.is_empty() && flags != ["--non-interactive"] || expected == yes;
        for (dist, count) in [("ProbeDep", 4), ("Probe", steps)] {
            let own = format!("Acme-UPT-{dist}-1.00.install.log");
            let own = std::fs::read_to_string(ran.run_dir.join(own)).unwrap();
            let every = ["configure", "build", "test", "install"];
            for (i, step) in every.into_iter().enumerate() {
                let start = format!("probe {dist} {step}: ");
                let is_line = |line: &str| {
                    let rest = line.strip_prefix(&start);
                    // What is read can start within a line.
                    rest.is_some_and(|rest| {
                        rest == expected
                            || expected
                                .strip_suffix("typed")
                                .and_then(|vars| rest.strip_prefix(vars))
                                .is_some_and(|read| !read.is_empty() && "typed".ends_with(read))
                    })
                };
                let ran_it = i < count;
                let case = format!("{args:?} {dist} {step}: {}", ran.show());
                assert_eq!(own.lines().any(is_line), ran_it, "{case}");
                assert_eq!(all.lines().any(is_line), ran_it, "{case}");
                let on_console = ran.stderr.lines().any(is_line);
                assert_eq!(on_console, ran_it && shown, "{case}");
            }
        }
    }
}

/// One that asks when it is configured, like `Makefile.PL` files do, and one that does it
/// on its own and has no default.
fn asking_dists() -> Vec<MockDist> {
    vec![
        MockDist::new(
            "Acme-UPT-Asks",
            r#"  do { my $got = prompt('Which colour?', 'none'); print "got [$got]\n"; () },"#,
            ONLY_EUMM,
            &[],
        ),
        MockDist::new(
            "Acme-UPT-Insists",
            r#"  do {
                $| = 1;
                print 'Your token: ';
                my $got = <STDIN>;
                die "no token\n" unless defined $got;
                chomp $got;
                print "got [$got]\n";
                ();
            },"#,
            ONLY_EUMM,
            &[],
        ),
    ]
}

#[test]
fn a_question_can_be_answered_with_interactive() {
    let Some(mirror) = TestMirror::new("asks", &asking_dists()) else {
        return;
    };
    for (leaf, question) in [
        ("Asks", "Which colour? [none] "),
        ("Insists", "Your token: "),
    ] {
        let module = format!("Acme::UPT::{leaf}");
        let args = ["install", "--interactive", &module];
        let (mut cmd, base) = mirror.command(mirror.tmp.path(), leaf, &args, &[]);
        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (send, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0; 1024];
            while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                let _ = send.send(chunk[..n].to_vec());
            }
        });
        // It is not answered before it is there, which has no line end. If it never is,
        // this fails below, as there is then no answer.
        let mut text = Vec::new();
        let limit = std::time::Duration::from_secs(30);
        while !text.ends_with(question.as_bytes())
            && let Ok(more) = seen.recv_timeout(limit)
        {
            text.extend(more);
        }
        if text.ends_with(question.as_bytes()) {
            let _ = stdin.write_all(b"blue\n");
        }
        drop(stdin);
        seen.iter().for_each(|more| text.extend(more));
        let mut ran = Ran::new(child.wait_with_output().unwrap(), base);
        ran.stderr = String::from_utf8(text).unwrap();
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(ran.installed(leaf), "{}", ran.show());
        let exchange = format!("{question}got [blue]\n");
        assert!(ran.stderr.contains(&exchange), "{}", ran.show());
        let label = format!("Acme-UPT-{leaf}-1.00");
        for log in [
            "install.log".to_string(),
            format!("{label}.install.log"),
            format!("{label}/install.log"),
        ] {
            let text = std::fs::read_to_string(ran.run_dir.join(&log)).unwrap();
            assert!(text.contains(&exchange), "{log}: {text}");
        }
    }

    // Without it, the default is used, and it fails if there is none.
    let ran = mirror.run("default", &["install", "-v", "Acme::UPT::Asks"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.stderr.contains("got [none]\n"), "{}", ran.show());
    let ran = mirror.run("no-default", &["install", "Acme::UPT::Insists"], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    assert!(ran.stderr.contains("use --interactive"), "{}", ran.show());
    let args = ["install", "--interactive", "Acme::UPT::Insists"];
    let ran = mirror.run("no-answer", &args, &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    assert!(!ran.stderr.contains("use --interactive"), "{}", ran.show());
}

#[test]
fn a_cpanfile_can_only_ask_with_interactive() {
    let Some(mirror) = TestMirror::new("cpanfile-asks", &mock_dists()) else {
        return;
    };
    let cpanfile = "print STDERR join(' ', map({ $ENV{$_} // '-' } \
        qw(NONINTERACTIVE_TESTING PERL_MM_USE_DEFAULT)), <STDIN> // 'EOF'), \"\\n\";";
    let dir = cpanfile_project(&mirror, "asks", cpanfile);
    for (flag, expected) in [("-v", "1 1 EOF\n"), ("--interactive", "- - typed\n")] {
        let args = ["installdeps", flag, "."];
        let (cmd, _) = mirror.command(&dir, flag, &args, &[]);
        let (code, stdout, stderr) = run_fetch(cmd, "typed\n");
        assert_eq!(code, Some(0), "{stdout}\n{stderr}");
        assert!(stderr.contains(expected), "{flag}: {stderr}");
    }
}

/// What makes `Makefile.PL` fail. That is not to be run for a static install.
const DIES: &str = "  do { die qq(configured by its script\\n) },";

/// Prerequisites for configuring that do not exist, so nothing can install them.
const CONFIGURE_UNAVAILABLE: &str = r#"{"configure":{"requires":{"Acme::UPT::Unavailable":"0"}}}"#;

const PASSING: &[(&str, &str)] = &[("ok.t", "print qq(1..1\\nok 1\\n);\n")];

/// Everything there can be in a distribution that is installed statically.
const STATIC_FILES: &[(&str, &str)] = &[
    (
        "lib/Acme/UPT/Full.pm",
        "package Acme::UPT::Full;\nour $VERSION = '1.00';\nuse AutoLoader 'AUTOLOAD';\n1;\n\
         __END__\n\nsub later { 'split' }\n\n=head1 NAME\n\nAcme::UPT::Full - everything\n\n=cut\n",
    ),
    (
        "lib/Acme/UPT/Full/Guide.pod",
        "=head1 NAME\n\nGuide - words\n",
    ),
    (
        "lib/Acme/UPT/Full/NoPod.pm",
        "package Acme::UPT::Full::NoPod;\n1;\n",
    ),
    (
        "script/acme-full",
        "#!perl -w\nuse Acme::UPT::Full;\nprint Acme::UPT::Full::later(), qq(\\n);\n\n\
         __END__\n\n=head1 NAME\n\nacme-full - a script\n",
    ),
];

/// The files below `dir`, by their path from there, with their mode.
fn installed_files(dir: &Path) -> std::collections::BTreeMap<String, u32> {
    use std::os::unix::fs::PermissionsExt;
    fn walk(top: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, u32>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(top, &path, out);
            } else {
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                let name = path.strip_prefix(top).unwrap().to_str().unwrap();
                out.insert(name.to_string(), mode);
            }
        }
    }
    let mut out = Default::default();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn a_static_install_is_like_one_with_the_script() {
    // The same, but one can only be installed statically and the other one is not.
    const EXE: &str = "  EXE_FILES => ['script/acme-full'],";
    let dists = |makefile, prereqs, declared| {
        vec![
            MockDist::new("Acme-UPT-Full", makefile, prereqs, PASSING)
                .declares(declared)
                .with_files(STATIC_FILES),
        ]
    };
    let Some(mirror) = TestMirror::new("static", &dists(DIES, CONFIGURE_UNAVAILABLE, "1")) else {
        return;
    };
    let usual = TestMirror::new("static-usual", &dists(EXE, ONLY_EUMM, "0")).unwrap();

    let ran = mirror.run("static", &["install", "Acme::UPT::Full"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let line = "Acme-UPT-Full-1.00  configure  ok (static install)\n";
    assert!(ran.stdout.contains(line), "{}", ran.show());
    let expected = usual.run("usual", &["install", "Acme::UPT::Full"], &[]);
    assert_eq!(expected.code, Some(0), "{}", expected.show());
    assert!(
        !expected.stdout.contains("static install"),
        "{}",
        expected.show()
    );

    let mut files = installed_files(&expected.install_base);
    // Only `make install` adds to this one.
    files.retain(|name, _| !name.ends_with("perllocal.pod"));
    let mut installed = installed_files(&ran.install_base);
    // Debian's `make install` sets a umask of its own, so there this one can be written
    // by the group, whatever the umask of the user is.
    for (name, mode) in files.iter_mut().chain(installed.iter_mut()) {
        if name.ends_with("/.packlist") {
            *mode &= !0o020;
        }
    }
    assert_eq!(installed, files);
    let names: Vec<&str> = files.keys().map(String::as_str).collect();
    for end in ["/.packlist", "/install.json", "/later.al", "bin/acme-full"] {
        assert!(
            names.iter().any(|name| name.ends_with(end)),
            "{end}: {names:?}"
        );
    }

    // The packlist has the same files.
    let packlist = |ran: &Ran| -> Vec<String> {
        let name = names
            .iter()
            .find(|name| name.ends_with(".packlist"))
            .unwrap();
        let text = std::fs::read_to_string(ran.install_base.join(name)).unwrap();
        let base = ran.install_base.to_str().unwrap().to_string();
        text.lines().map(|line| line.replace(&base, "")).collect()
    };
    assert_eq!(packlist(&ran), packlist(&expected));

    // The script runs, with what was split off.
    let out = Command::new(ran.install_base.join("bin/acme-full"))
        .env("PERL5LIB", ran.install_base.join("lib/perl5"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "split\n", "{out:?}");

    // It is known to be installed now.
    let (mut cmd, _) = mirror.command(mirror.tmp.path(), "static", &["install", "--dist"], &[]);
    let out = cmd.arg("Acme-UPT-Full").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("skipped (already installed)"), "{stdout}");
}

#[test]
fn shared_files_are_installed_statically() {
    let dists = [MockDist::new("Acme-UPT-Share", DIES, "{}", &[])
        .declares("\"1\"")
        .with_files(&[("share/deep/er/data.txt", "data\n"), ("share/.hidden", "")])];
    let Some(mirror) = TestMirror::new("static-share", &dists) else {
        return;
    };
    let ran = mirror.run("share", &["install", "-v", "Acme::UPT::Share"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.stderr.contains("No tests defined."), "{}", ran.show());
    let share = "lib/perl5/auto/share/dist/Acme-UPT-Share";
    let files = installed_files(&ran.install_base);
    for name in ["deep/er/data.txt", ".hidden"] {
        assert!(files.contains_key(&format!("{share}/{name}")), "{files:?}");
    }
    // What the steps did is in the logs and the JSON like for any other.
    let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
    for text in [
        "Acme-UPT-Share-1.00  build =====\n",
        "cp share/.hidden ",
        "Installing ",
    ] {
        assert!(log.contains(text), "{text}: {log}");
        assert!(ran.stderr.contains(text), "{text}: {}", ran.show());
    }
    let json = ran.run_dir.join("Acme-UPT-Share-1.00.build.json");
    let json = std::fs::read_to_string(json).unwrap();
    assert!(json.contains("cp share/.hidden "), "{json}");
}

#[test]
fn a_static_install_is_only_for_those_that_are_eligible() {
    let dist = |name| MockDist::new(name, "", "{}", &[]);
    let dists = [
        dist("Acme-UPT-Absent"),
        dist("Acme-UPT-Zero").declares("0"),
        dist("Acme-UPT-Newer").declares("2"),
        dist("Acme-UPT-Odd").declares("true"),
        dist("Acme-UPT-Dynamic").declares("1").dynamic(),
        dist("Acme-UPT-Generated")
            .declares("1")
            .with_files(&[("lib/Acme/UPT/Generated/X.pm.PL", "1;\n")]),
        dist("Acme-UPT-Built")
            .declares("1")
            .with_files(&[("blib/lib/Acme/UPT/Other.pm", "1;\n")]),
    ];
    let Some(mirror) = TestMirror::new("static-not", &dists) else {
        return;
    };
    for (leaf, why) in [
        ("Absent", None),
        ("Zero", None),
        ("Newer", Some("x_static_install 2 is not supported")),
        ("Odd", Some("x_static_install true is not supported")),
        ("Dynamic", Some("has to be configured")),
        (
            "Generated",
            Some("lib/Acme/UPT/Generated/X.pm.PL has to be built"),
        ),
        ("Built", Some("it comes with a blib")),
    ] {
        let ran = mirror.run(leaf, &["test", &format!("Acme::UPT::{leaf}")], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(!ran.stdout.contains("static install"), "{}", ran.show());
        let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
        assert!(log.contains("Writing Makefile for"), "{leaf}: {log}");
        match why {
            Some(why) => assert!(log.contains(why), "{leaf}: {log}"),
            None => assert!(!log.contains("no static install"), "{leaf}: {log}"),
        }
    }
}

#[test]
fn no_static_install_runs_the_script_of_dependencies_too() {
    const NEEDS: &str = r#"{"runtime":{"requires":{"Acme::UPT::Below":"0"}}}"#;
    let dists = [
        MockDist::new("Acme-UPT-Above", "", NEEDS, PASSING).declares("1"),
        MockDist::new("Acme-UPT-Below", "", "{}", PASSING).declares("1"),
    ];
    let Some(mirror) = TestMirror::new("static-opt-out", &dists) else {
        return;
    };
    for (flags, count) in [(&[][..], 0), (&["--no-static-install"], 2)] {
        let args = [&["install", "Acme::UPT::Above"], flags].concat();
        let ran = mirror.run(&format!("out-{count}"), &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(
            ran.installed("Above") && ran.installed("Below"),
            "{}",
            ran.show()
        );
        let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
        assert_eq!(log.matches("Writing Makefile for").count(), count, "{log}");
        let reported = ran.stdout.matches("(static install)").count();
        assert_eq!(reported, 2 - count, "{}", ran.show());
    }

    // The metadata in a local directory need not be up to date.
    let parent = mirror.tmp.path().join("local");
    dists[1].write_tree(&parent);
    let dir = parent.join(dists[1].dir_name());
    let ran = mirror.run_in(&dir, "local", &["test", "."], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(dir.join("Makefile").is_file());
}

#[test]
fn the_commands_do_their_part_of_a_static_install() {
    const NEEDS: &str = r#"{"configure":{"requires":{"Acme::UPT::Unavailable":"0"}},
        "test":{"requires":{"Acme::UPT::ForTest":"0"}},
        "runtime":{"requires":{"Acme::UPT::ForUse":"0"}}}"#;
    const FAILING: &[(&str, &str)] = &[
        ("t/deep/no.t", "print qq(1..1\\nnot ok 1\\n);\n"),
        ("t/yes.t", PASSING[0].1),
    ];
    const OLD: &str = r#"{"runtime":{"requires":{"perl":"7.0","Acme::UPT::ForUse":"0"}}}"#;
    const OLD_TEST: &str = r#"{"test":{"requires":{"perl":"7.0"}}}"#;
    let dist = |name, prereqs| MockDist::new(name, DIES, prereqs, &[]).declares("1");
    let dists = [
        MockDist::new("Acme-UPT-Goal", DIES, NEEDS, PASSING).declares("1"),
        dist("Acme-UPT-ForTest", "{}"),
        dist("Acme-UPT-ForUse", "{}"),
        dist("Acme-UPT-Fails", "{}").with_files(FAILING),
        dist("Acme-UPT-Future", OLD),
        dist("Acme-UPT-FutureTest", OLD_TEST),
    ];
    let Some(mirror) = TestMirror::new("static-goals", &dists) else {
        return;
    };
    for (tag, args, target, for_test) in [
        ("install", &["install"][..], true, true),
        ("install-n", &["install", "-n"], true, false),
        ("test", &["test"], false, true),
        ("deps", &["installdeps"], false, true),
        ("deps-n", &["installdeps", "-n"], false, false),
    ] {
        let ran = mirror.run(tag, &[args, &["Acme::UPT::Goal"]].concat(), &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.installed("Goal"), target, "{}", ran.show());
        assert_eq!(ran.installed("ForTest"), for_test, "{}", ran.show());
        assert!(ran.installed("ForUse"), "{}", ran.show());
        let built = ran.run_dir.join("Acme-UPT-Goal-1.00/blib").exists();
        assert_eq!(built, args[0] != "installdeps", "{}", ran.show());
        let tested = ran.stdout.contains("Acme-UPT-Goal-1.00  test  ok");
        assert_eq!(tested, ["install", "test"].contains(&tag), "{}", ran.show());
    }

    // A failure is one, and is not tried again with the script.
    for command in ["install", "test"] {
        let ran = mirror.run(
            &format!("fails-{command}"),
            &[command, "Acme::UPT::Fails"],
            &[],
        );
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        assert!(!ran.installed("Fails"), "{}", ran.show());
        assert!(ran.stdout.contains("test  FAILED"), "{}", ran.show());
        assert!(ran.stderr.contains("--no-static-install"), "{}", ran.show());
        assert!(
            ran.stderr.contains("test failed for Acme-UPT-Fails"),
            "{}",
            ran.show()
        );
        let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
        assert!(log.contains("t/deep/no.t"), "{log}");
        assert!(!log.contains("configured by its script"), "{log}");
    }
    let ran = mirror.run("fails-n", &["install", "-n", "Acme::UPT::Fails"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());

    // The script is what would have checked that. Nothing is installed for it.
    for command in ["install", "test", "installdeps"] {
        let tag = format!("future-{command}");
        let ran = mirror.run(&tag, &[command, "Acme::UPT::Future"], &[]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        assert!(ran.stderr.contains("needs perl 7.0"), "{}", ran.show());
        assert!(!ran.installed("ForUse"), "{}", ran.show());
    }
    // The tests are not run, so it does not matter what they need.
    for (command, flag, code) in [
        ("installdeps", "-v", 1),
        ("installdeps", "-n", 0),
        ("install", "-n", 0),
        ("test", "-n", 1),
    ] {
        let tag = format!("future-test-{command}{flag}");
        let ran = mirror.run(&tag, &[command, flag, "Acme::UPT::FutureTest"], &[]);
        assert_eq!(ran.code, Some(code), "{}", ran.show());
    }
}

#[test]
fn a_static_install_enforces_conflicts() {
    // Only known to be a conflict once it is installed.
    const MODULE: &str = r#"{"runtime":{"requires":{"Acme::UPT::Other":"0"},
        "conflicts":{"Acme::UPT::Other":"<= 1.0"}}}"#;
    const FINE: &str = r#"{"runtime":{"requires":{"Acme::UPT::Other":"0"},
        "conflicts":{"Acme::UPT::Other":"< 1.0","perl":"< 5.006"}}}"#;
    const PERL: &str = r#"{"runtime":{"requires":{"Acme::UPT::Other":"0"},
        "conflicts":{"perl":">= 5.006"}}}"#;
    const TEST: &str = r#"{"runtime":{"requires":{"Acme::UPT::Other":"0"}},
        "test":{"conflicts":{"Acme::UPT::Other":"<= 1.0"}}}"#;
    const CONFIGURE: &str = r#"{"runtime":{"requires":{"Acme::UPT::Other":"0"}},
        "configure":{"conflicts":{"Acme::UPT::Other":"<= 1.0","perl":">= 5.006"}}}"#;
    let dist = |name, prereqs| MockDist::new(name, DIES, prereqs, PASSING).declares("1");
    let dists = [
        dist("Acme-UPT-Other", "{}"),
        dist("Acme-UPT-Module", MODULE),
        dist("Acme-UPT-Fine", FINE),
        dist("Acme-UPT-Perl", PERL),
        dist("Acme-UPT-InTest", TEST),
        dist("Acme-UPT-Configure", CONFIGURE),
    ];
    let Some(mirror) = TestMirror::new("static-conflicts", &dists) else {
        return;
    };
    let module = Some("conflicts with what is installed: Acme::UPT::Other");
    let perl = Some("conflicts with perl >= 5.006, and this is 5.");
    for (leaf, args, why) in [
        ("Module", &["install"][..], module),
        ("Module", &["test"], module),
        ("Module", &["installdeps", "-n"], module),
        ("Fine", &["install"], None),
        ("Perl", &["install", "-n"], perl),
        ("Perl", &["installdeps"], perl),
        ("InTest", &["install"], module),
        ("InTest", &["install", "-n"], None),
        ("InTest", &["test", "-n"], module),
        ("InTest", &["installdeps", "-n"], None),
        ("Configure", &["install"], None),
    ] {
        let tag = format!("{leaf}-{}", args.concat());
        let spec = format!("Acme::UPT::{leaf}");
        let ran = mirror.run(&tag, &[args, &[&spec]].concat(), &[]);
        assert_eq!(ran.code, Some(why.is_some().into()), "{}", ran.show());
        assert!(ran.stderr.contains(why.unwrap_or("")), "{}", ran.show());
        let installed = why.is_none() && args[0] == "install";
        assert_eq!(ran.installed(leaf), installed, "{}", ran.show());
        // That about the perl is known before anything is installed.
        assert_eq!(ran.installed("Other"), leaf != "Perl", "{}", ran.show());
    }
}

#[test]
fn a_static_install_needs_the_versions_it_asks_for() {
    const NEWER: &str = r#"{"runtime":{"requires":{"Acme::UPT::Other":"2.0"}}}"#;
    const TEST: &str = r#"{"test":{"requires":{"Acme::UPT::Other":"2.0"}}}"#;
    const OPTIONAL: &str = r#"{"runtime":{"recommends":{"Acme::UPT::Other":"2.0"}}}"#;
    const BELOW: &str = r#"{"runtime":{"requires":{"Acme::UPT::Newer":"0"}}}"#;
    let dist = |name, prereqs| MockDist::new(name, DIES, prereqs, PASSING).declares("1");
    let dists = [
        // This is 1.00, and the latest there is.
        dist("Acme-UPT-Other", "{}"),
        dist("Acme-UPT-Newer", NEWER),
        dist("Acme-UPT-InTest", TEST),
        dist("Acme-UPT-Optional", OPTIONAL),
        dist("Acme-UPT-Above", BELOW),
    ];
    let Some(mirror) = TestMirror::new("static-versions", &dists) else {
        return;
    };
    for (leaf, args, ok) in [
        ("Newer", &["install"][..], false),
        ("Newer", &["install", "-n"], false),
        ("Newer", &["test"], false),
        ("Newer", &["installdeps"], false),
        ("Newer", &["installdeps", "-n"], false),
        // It is not only about what was asked for.
        ("Above", &["install", "-n"], false),
        ("InTest", &["install"], false),
        ("InTest", &["install", "-n"], true),
        ("InTest", &["test", "-n"], false),
        ("InTest", &["installdeps", "-n"], true),
        ("Optional", &["install"], true),
        ("Optional", &["install", "--try-recommended"], true),
        ("Optional", &["install", "--recommended"], false),
    ] {
        let tag = format!("{leaf}-{}", args.concat());
        let spec = format!("Acme::UPT::{leaf}");
        let ran = mirror.run(&tag, &[args, &[&spec]].concat(), &[]);
        assert_eq!(ran.code, Some((!ok).into()), "{}", ran.show());
        if !ok {
            let why = "is installed as 1.00";
            assert!(ran.stderr.contains(why), "{}", ran.show());
        }
        let installed = ok && args[0] == "install";
        assert_eq!(ran.installed(leaf), installed, "{}", ran.show());
    }
}

#[test]
fn static_installs_can_need_each_other() {
    const ONE: &str = r#"{"runtime":{"requires":{"Acme::UPT::Two":"0"}}}"#;
    const TWO: &str = r#"{"runtime":{"requires":{"Acme::UPT::Three":"0"}}}"#;
    const THREE: &str = r#"{"runtime":{"requires":{"Acme::UPT::One":"0"}}}"#;
    let dist = |name, prereqs| MockDist::new(name, DIES, prereqs, PASSING).declares("1");
    let dists = [
        dist("Acme-UPT-One", ONE),
        dist("Acme-UPT-Two", TWO),
        dist("Acme-UPT-Three", THREE),
    ];
    let Some(mirror) = TestMirror::new("static-ring", &dists) else {
        return;
    };
    for command in ["install", "test", "installdeps"] {
        let ran = mirror.run(command, &[command, "Acme::UPT::One"], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(ran.installed("One"), command == "install", "{}", ran.show());
        assert!(
            ran.installed("Two") && ran.installed("Three"),
            "{}",
            ran.show()
        );
    }
}

const EPHEMERAL: &str = "--ephemeral-build-deps";

/// One distribution that needs others in every phase, and what those need.
fn ephemeral_dists() -> Vec<MockDist> {
    // It fails if something is not there when it is needed.
    const CONFIGURE: &str = "  do { require Acme::UPT::Conf; () },\n\
        BUILD_REQUIRES => { 'Acme::UPT::Bld' => 0 },";
    const NEEDS: &str = r#"{"configure":{"requires":{"Acme::UPT::Conf":"0"}},
        "build":{"requires":{"Acme::UPT::Bld":"0"}},
        "test":{"requires":{"Acme::UPT::Tst":"0"}},
        "runtime":{"requires":{"Acme::UPT::Run":"0"}}}"#;
    const USES: &[(&str, &str)] = &[(
        "uses.t",
        "use Acme::UPT::Conf; use Acme::UPT::Bld; use Acme::UPT::Tst; use Acme::UPT::Run;\n\
         print qq(1..1\\n), `acme-tst`;\n",
    )];
    const SCRIPT: &[(&str, &str)] = &[(
        "script/acme-tst",
        "#!perl\nuse Acme::UPT::TstDeep;\nprint qq(ok 1\\n);\n",
    )];
    const RUN: &str = r#"{"runtime":{"requires":{"Acme::UPT::Deep":"0"}},
        "test":{"requires":{"Acme::UPT::Shared":"0"}}}"#;
    const TST: &str = r#"{"runtime":{"requires":{"Acme::UPT::TstDeep":"0"}}}"#;
    // The first one is built before this is known to be needed at runtime.
    const LATE: &str = r#"{"runtime":{"requires":{"Acme::UPT::First":"0"}},
        "test":{"requires":{"Acme::UPT::Tst":"0"}}}"#;
    const FIRST: &str = r#"{"test":{"requires":{"Acme::UPT::Shared":"0"}},
        "runtime":{"requires":{"Acme::UPT::Second":"0"}}}"#;
    const SHARED: &str = r#"{"runtime":{"requires":{"Acme::UPT::Deep":"0"}},
        "test":{"requires":{"Acme::UPT::Tst":"0"}}}"#;
    const NEEDS_SHARED: &str = r#"{"runtime":{"requires":{"Acme::UPT::Shared":"0"}}}"#;
    let plain = |name| MockDist::new(name, "", ONLY_EUMM, PASSING);
    vec![
        MockDist::new("Acme-UPT-Goal", CONFIGURE, NEEDS, USES),
        plain("Acme-UPT-Conf"),
        plain("Acme-UPT-Bld"),
        MockDist::new(
            "Acme-UPT-Tst",
            "  EXE_FILES => ['script/acme-tst'],",
            TST,
            PASSING,
        )
        .with_files(SCRIPT),
        plain("Acme-UPT-TstDeep"),
        MockDist::new("Acme-UPT-Run", "", RUN, PASSING),
        plain("Acme-UPT-Deep"),
        MockDist::new("Acme-UPT-Late", "", LATE, PASSING),
        MockDist::new("Acme-UPT-First", "", FIRST, PASSING),
        MockDist::new("Acme-UPT-Shared", "", SHARED, PASSING),
        MockDist::new("Acme-UPT-Second", "", NEEDS_SHARED, PASSING),
        // What these need is only known once they are configured.
        MockDist::new(
            "Acme-UPT-Dynamic",
            "  PREREQ_PM => { 'Acme::UPT::Run' => 0 }, TEST_REQUIRES => { 'Acme::UPT::Tst' => 0 },",
            ONLY_EUMM,
            PASSING,
        )
        .dynamic(),
        MockDist::new(
            "Acme-UPT-Fails",
            "",
            r#"{"test":{"requires":{"Acme::UPT::Tst":"0"}}}"#,
            &[("no.t", "print qq(1..1\\nnot ok 1\\n);\n")],
        ),
    ]
}

/// What is in the install base is `expected`, and works without what was removed.
fn assert_only_runtime(ran: &Ran, expected: &[&str]) {
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let mut found: Vec<String> = std::fs::read_dir(ran.install_base.join("lib/perl5/Acme/UPT"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| path.file_stem().unwrap().to_str().unwrap().to_string())
        .collect();
    found.sort();
    assert_eq!(found, expected, "{}", ran.show());
    let mut perl = Command::new("perl");
    perl.env("PERL5LIB", ran.install_base.join("lib/perl5"));
    for leaf in expected {
        perl.arg(format!("-MAcme::UPT::{leaf}"));
    }
    let out = perl.args(["-e", "1"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_removed(ran);
}

/// The temporary directory is gone, and nothing that is installed refers to it.
fn assert_removed(ran: &Ran) {
    let dir = ran.run_dir.join("ephemeral");
    assert!(!dir.exists(), "{}", ran.show());
    if !ran.install_base.exists() {
        return;
    }
    for name in installed_files(&ran.install_base).keys() {
        let content = std::fs::read(ran.install_base.join(name)).unwrap();
        let content = String::from_utf8_lossy(&content);
        assert!(!content.contains(dir.to_str().unwrap()), "{name}");
    }
}

#[test]
fn only_runtime_prerequisites_are_kept_with_ephemeral_build_deps() {
    let Some(mirror) = TestMirror::new("ephemeral", &ephemeral_dists()) else {
        return;
    };
    let ran = mirror.run("install", &["install", EPHEMERAL, "Acme::UPT::Goal"], &[]);
    assert_only_runtime(&ran, &["Deep", "Goal", "Run"]);
    // Nothing is left out: all of them were tested.
    for leaf in [
        "Conf", "Bld", "Tst", "TstDeep", "Shared", "Run", "Deep", "Goal",
    ] {
        assert!(ran.steps(leaf).contains(&"test"), "{leaf}: {}", ran.show());
        let ephemeral = format!("Acme-UPT-{leaf}-1.00  install  ok (ephemeral)\n");
        let kept = ["Run", "Deep", "Goal"].contains(&leaf);
        assert_eq!(ran.stdout.contains(&ephemeral), !kept, "{}", ran.show());
    }
    // The logs are.
    for file in ["install.log", "Acme-UPT-Tst-1.00.install.log"] {
        assert!(ran.run_dir.join(file).is_file(), "{file}");
    }

    let ran = mirror.run("deps", &["installdeps", EPHEMERAL, "Acme::UPT::Goal"], &[]);
    assert_only_runtime(&ran, &["Deep", "Run"]);
    // There is no use for these, since it is not built.
    assert!(ran.steps("Bld").is_empty(), "{}", ran.show());
    assert!(ran.steps("Conf").is_empty(), "{}", ran.show());

    let args = ["install", EPHEMERAL, "Acme::UPT::Dynamic"];
    let ran = mirror.run("dynamic", &args, &[]);
    assert_only_runtime(&ran, &["Deep", "Dynamic", "Run"]);
    assert!(ran.steps("Tst").contains(&"install"), "{}", ran.show());
    let args = ["installdeps", EPHEMERAL, "Acme::UPT::Dynamic"];
    let ran = mirror.run("dynamic-deps", &args, &[]);
    assert_only_runtime(&ran, &["Deep", "Run"]);
    assert!(ran.steps("Tst").contains(&"install"), "{}", ran.show());

    let args = ["install", "-n", EPHEMERAL, "Acme::UPT::Goal"];
    let ran = mirror.run("no-test", &args, &[]);
    assert_only_runtime(&ran, &["Deep", "Goal", "Run"]);
    assert!(ran.steps("Tst").is_empty(), "{}", ran.show());
    assert!(ran.steps("Bld").contains(&"install"), "{}", ran.show());

    // Without it, all of them are.
    let ran = mirror.run("usual", &["installdeps", "Acme::UPT::Goal"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.installed("Tst") && ran.installed("Conf"));
}

#[test]
fn what_turns_out_to_be_needed_at_runtime_is_kept() {
    let Some(mirror) = TestMirror::new("ephemeral-late", &ephemeral_dists()) else {
        return;
    };
    // In one distribution, and in two that were asked for.
    for (tag, args, expected) in [
        (
            "late",
            &["Acme::UPT::Late"][..],
            &["Deep", "First", "Late", "Second", "Shared"][..],
        ),
        (
            "both",
            &["Acme::UPT::Run", "Acme::UPT::Shared"],
            &["Deep", "Run", "Shared"],
        ),
    ] {
        let ran = mirror.run(tag, &[&["install", EPHEMERAL], args].concat(), &[]);
        assert_only_runtime(&ran, expected);
        // Its tests are only run once.
        let tested = ran
            .stdout
            .matches("Acme-UPT-Shared-1.00  test  ok\n")
            .count();
        assert_eq!(tested, 1, "{}", ran.show());
        if tag == "both" {
            let line = "Acme-UPT-Shared-1.00  test  skipped (passed before)\n";
            assert!(ran.stdout.contains(line), "{}", ran.show());
            let line = "Acme-UPT-Shared-1.00  install  ok (ephemeral)\n";
            assert!(ran.stdout.contains(line), "{}", ran.show());
        }
    }
}

#[test]
fn what_is_installed_already_is_used_with_ephemeral_build_deps() {
    let Some(mirror) = TestMirror::new("ephemeral-reuse", &ephemeral_dists()) else {
        return;
    };
    let ran = mirror.run("reuse", &["install", "Acme::UPT::Tst"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let ran = mirror.run("reuse", &["install", EPHEMERAL, "Acme::UPT::Shared"], &[]);
    assert_only_runtime(&ran, &["Deep", "Shared", "Tst", "TstDeep"]);
    assert!(ran.steps("Tst").is_empty(), "{}", ran.show());
}

#[test]
fn nothing_ephemeral_is_left_after_a_failure() {
    let Some(mirror) = TestMirror::new("ephemeral-fails", &ephemeral_dists()) else {
        return;
    };
    let ran = mirror.run("fails", &["install", EPHEMERAL, "Acme::UPT::Fails"], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    assert!(ran.stdout.contains("install  ok (ephemeral)"));
    assert!(!ran.installed("Fails") && !ran.installed("Tst"));
    assert_removed(&ran);
    assert!(ran.run_dir.join("install.log").is_file());
}

#[test]
fn only_the_runtime_prerequisites_in_a_cpanfile_are_kept() {
    let Some(mirror) = TestMirror::new("ephemeral-file", &ephemeral_dists()) else {
        return;
    };
    // An option that is not supported does not matter for what is not needed.
    let cpanfile = "requires 'Acme::UPT::Run';\n\
        on configure => sub { requires 'Acme::UPT::Conf', git => 'nowhere' };\n\
        on build => sub { requires 'Acme::UPT::Bld' };\n\
        on test => sub { requires 'Acme::UPT::Tst', git => 'nowhere' };\n";
    let dir = cpanfile_project(&mirror, "app", cpanfile);
    for spec in [".", "./cpanfile"] {
        let tag = format!("file-{}", spec.len());
        let ran = mirror.run_in(&dir, &tag, &["installdeps", EPHEMERAL, spec], &[]);
        assert_only_runtime(&ran, &["Deep", "Run"]);
        assert!(ran.steps("Conf").is_empty(), "{}", ran.show());
        // It is needed otherwise.
        let ran = mirror.run_in(&dir, "file-all", &["installdeps", "-n", spec], &[]);
        assert_eq!(ran.code, Some(1), "{}", ran.show());
        let message = "which is not supported: Acme::UPT::Conf (";
        assert!(ran.stderr.contains(message), "{}", ran.show());
    }

    // This one has to be configured, and that needs one of them.
    let goal = &ephemeral_dists()[0];
    goal.write_tree(mirror.tmp.path());
    let dir = mirror.tmp.path().join(goal.dir_name());
    let ran = mirror.run_in(&dir, "local", &["installdeps", EPHEMERAL, "."], &[]);
    assert_only_runtime(&ran, &["Deep", "Run"]);
    assert!(ran.steps("Conf").contains(&"install"), "{}", ran.show());
    let ran = mirror.run_in(&dir, "local-install", &["install", EPHEMERAL, "."], &[]);
    assert_only_runtime(&ran, &["Deep", "Goal", "Run"]);
    // So it matters where that is to come from.
    std::fs::write(dir.join("cpanfile"), cpanfile).unwrap();
    let ran = mirror.run_in(&dir, "local-git", &["installdeps", EPHEMERAL, "."], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    let message = "which is not supported: Acme::UPT::Conf (";
    assert!(ran.stderr.contains(message), "{}", ran.show());
}

#[test]
fn static_installs_work_with_ephemeral_build_deps() {
    const NEEDS: &str = r#"{"test":{"requires":{"Acme::UPT::ForTest":"0"}},
        "runtime":{"requires":{"Acme::UPT::ForUse":"0"}}}"#;
    let dist = |name, prereqs| MockDist::new(name, DIES, prereqs, PASSING).declares("1");
    let dists = [
        dist("Acme-UPT-Native", NEEDS),
        dist("Acme-UPT-ForTest", "{}"),
        dist("Acme-UPT-ForUse", "{}"),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-static", &dists) else {
        return;
    };
    let ran = mirror.run("static", &["install", EPHEMERAL, "Acme::UPT::Native"], &[]);
    assert_only_runtime(&ran, &["ForUse", "Native"]);
    assert!(ran.steps("ForTest").contains(&"test"), "{}", ran.show());
}

// Like one that links to the shared library of an `Alien`: configuring it writes down
// where that is.
macro_rules! linked {
    ($name:literal, $more:literal) => {
        linked!($name, $more, "Acme::UPT::Lib")
    };
    // With what loads that.
    ($name:literal, $more:literal, $loads:literal) => {
        concat!(
            "  do { require ",
            $loads,
            "; open my $f, '>', 'lib/Acme/UPT/Path.pm' or die;\n",
            "    print $f \"package Acme::UPT::Path; our \\$VERSION = 1;\n",
            "    -f '$INC{'Acme/UPT/Lib.pm'}' or die 'gone';\n1;\n\"; close $f; () },\n",
            "  PM => { map { ($_ => '$(INST_LIB)/Acme/UPT/' . ($_ =~ m{Path} ? '",
            $name,
            "Path.pm' : '",
            $name,
            ".pm')) } 'lib/Acme/UPT/Path.pm', 'lib/Acme/UPT/",
            $name,
            ".pm' },\n",
            $more
        )
    };
}

#[test]
fn what_is_kept_does_not_refer_to_what_was_removed() {
    const DECLARED: &str = r#"{"configure":{"requires":{"Acme::UPT::Lib":"0"}},
        "runtime":{"requires":{"Acme::UPT::Lib":"0"}}}"#;
    const CONFIGURE: &str = r#"{"configure":{"requires":{"Acme::UPT::Lib":"0"}}}"#;
    const EARLIER: &str = r#"{"configure":{"requires":{"Acme::UPT::Lib":"0"}},
        "runtime":{"requires":{"Acme::UPT::First":"0","Acme::UPT::Lib":"0"}}}"#;
    const FIRST: &str = r#"{"test":{"requires":{"Acme::UPT::User":"0"}}}"#;
    let dists = [
        MockDist::new("Acme-UPT-Lib", "", "{}", PASSING),
        MockDist::new("Acme-UPT-Declared", linked!("Declared", ""), DECLARED, &[]),
        // That it is needed at runtime is only known once it is configured.
        MockDist::new(
            "Acme-UPT-Found",
            linked!("Found", "  PREREQ_PM => { 'Acme::UPT::Lib' => 0 },"),
            CONFIGURE,
            &[],
        )
        .dynamic(),
        // It is there for something else before that.
        MockDist::new("Acme-UPT-Earlier", linked!("Earlier", ""), EARLIER, &[]),
        MockDist::new("Acme-UPT-First", "", FIRST, PASSING),
        // What is only there for the build still works after that.
        MockDist::new("Acme-UPT-User", linked!("User", ""), CONFIGURE, &[]),
        MockDist::new(
            "Acme-UPT-Last",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Earlier":"0"}},
                "test":{"requires":{"Acme::UPT::User":"0"}}}"#,
            &[(
                "user.t",
                "use Acme::UPT::UserPath; print qq(1..1\\nok 1\\n);\n",
            )],
        ),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-path", &dists) else {
        return;
    };
    for (specs, expected, builds) in [
        (
            &["Acme::UPT::Declared"][..],
            &["Declared", "DeclaredPath", "Lib"][..],
            1,
        ),
        (&["Acme::UPT::Found"], &["Found", "FoundPath", "Lib"], 2),
        (
            &["Acme::UPT::First", "Acme::UPT::Earlier"],
            &["Earlier", "EarlierPath", "First", "Lib"],
            2,
        ),
        (
            &["Acme::UPT::First", "Acme::UPT::Last"],
            &["Earlier", "EarlierPath", "First", "Last", "Lib"],
            2,
        ),
    ] {
        let tag = specs.concat().replace("::", "");
        let ran = mirror.run(&tag, &[&["install", EPHEMERAL], specs].concat(), &[]);
        assert_only_runtime(&ran, expected);
        let built = ran.stdout.matches("Acme-UPT-Lib-1.00  build  ok").count();
        assert_eq!(built, builds, "{}", ran.show());
        // If it was known in time, it is only configured once.
        let again = ran.stdout.contains("configure  ok (again)");
        let late = ["Acme::UPT::Found", "Acme::UPT::Last"].contains(specs.last().unwrap());
        assert_eq!(again, late, "{}", ran.show());
    }
}

#[test]
fn a_temporary_version_does_not_hide_the_one_that_is_kept() {
    macro_rules! needs {
        ($version:literal, $more:literal) => {
            concat!(
                r#"{"configure":{"requires":{"Acme::UPT::Lib":"0.5"}},
                    "runtime":{"requires":{"Acme::UPT::Lib":""#,
                $version,
                r#""}}"#,
                $more,
                "}"
            )
        };
    }
    const NEW: &str = r#"{"test":{"requires":{"Acme::UPT::Lib":"1.00"}}}"#;
    const CONFIGURE: &str = r#"{"configure":{"requires":{"Acme::UPT::Lib":"0.5"}}}"#;
    let dists = [
        MockDist::new("Acme-UPT-Lib", "", "{}", PASSING),
        MockDist::new("Acme-UPT-Tool", "", NEW, PASSING),
        MockDist::new("Acme-UPT-Any", linked!("Any", ""), needs!("0.5", ""), &[]),
        MockDist::new(
            "Acme-UPT-Old",
            linked!("Old", ""),
            needs!(">= 0.5, < 1", ""),
            &[],
        ),
        // The temporary one only gets there after this is configured.
        MockDist::new(
            "Acme-UPT-Own",
            linked!("Own", ""),
            needs!("0.5", r#","test":{"requires":{"Acme::UPT::Lib":"1.00"}}"#),
            PASSING,
        ),
        MockDist::new(
            "Acme-UPT-OldOwn",
            linked!("OldOwn", ""),
            needs!("< 1", r#","test":{"requires":{"Acme::UPT::Tool":"0"}}"#),
            PASSING,
        ),
        // What it allows is only known once it is configured.
        MockDist::new(
            "Acme-UPT-Found",
            linked!("Found", "  PREREQ_PM => { 'Acme::UPT::Lib' => '< 1' },"),
            CONFIGURE,
            &[],
        )
        .dynamic(),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-shadow", &dists) else {
        return;
    };
    for (leaf, with_tool, version, again) in [
        ("Any", true, "1.00", false),
        ("Old", true, "0.5", false),
        ("Own", false, "1.00", true),
        ("OldOwn", false, "0.5", true),
        ("Found", true, "0.5", true),
    ] {
        let spec = format!("Acme::UPT::{leaf}");
        let mut args = vec!["install", EPHEMERAL];
        if with_tool {
            args.push("Acme::UPT::Tool");
        }
        args.push(&spec);
        let (_, install_base) = mirror.command(mirror.tmp.path(), leaf, &args, &[]);
        let lib = install_base.join("lib/perl5/Acme/UPT/Lib.pm");
        std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
        std::fs::write(&lib, "package Acme::UPT::Lib;\nour $VERSION = '0.5';\n1;\n").unwrap();

        let ran = mirror.run(leaf, &args, &[]);
        let path = format!("{leaf}Path");
        let mut expected = vec!["Lib", leaf, &path];
        if with_tool {
            expected.push("Tool");
        }
        expected.sort();
        assert_only_runtime(&ran, &expected);
        let found = std::fs::read_to_string(&lib).unwrap();
        assert!(found.contains(version), "{leaf}: {found}\n{}", ran.show());
        let line = format!("Acme-UPT-{leaf}-1.00  configure  ok (again)\n");
        assert_eq!(ran.stdout.contains(&line), again, "{}", ran.show());
    }
}

#[test]
fn what_is_found_when_it_is_configured_again_is_installed() {
    // Each time, one more of them is there for good.
    const CONFIGURE: &str = "  do { require Acme::UPT::One; require Acme::UPT::Two; () },\n\
        PREREQ_PM => { 'Acme::UPT::One' => 0,\n\
          $INC{'Acme/UPT/One.pm'} =~ m{/ephemeral/} ? () : ('Acme::UPT::Two' => 0),\n\
          $INC{'Acme/UPT/Two.pm'} =~ m{/ephemeral/} ? () : ('Acme::UPT::Extra' => 0) },";
    const NEEDS: &str = r#"{"configure":{"requires":{"Acme::UPT::One":"0","Acme::UPT::Two":"0"}}}"#;
    const EXTRA: &str = r#"{"runtime":{"requires":{"Acme::UPT::Deep":"0"}},
        "test":{"requires":{"Acme::UPT::Tst":"0"}}}"#;
    let plain = |name| MockDist::new(name, "", ONLY_EUMM, PASSING);
    let dists = [
        MockDist::new(
            "Acme-UPT-Goal",
            CONFIGURE,
            NEEDS,
            &[(
                "uses.t",
                "use Acme::UPT::Extra; print qq(1..1\\nok 1\\n);\n",
            )],
        )
        .dynamic(),
        plain("Acme-UPT-One"),
        plain("Acme-UPT-Two"),
        MockDist::new("Acme-UPT-Extra", "", EXTRA, PASSING),
        plain("Acme-UPT-Deep"),
        plain("Acme-UPT-Tst"),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-again", &dists) else {
        return;
    };
    for (command, expected) in [
        ("install", &["Deep", "Extra", "Goal", "One", "Two"][..]),
        ("installdeps", &["Deep", "Extra", "One", "Two"]),
    ] {
        let ran = mirror.run(command, &[command, EPHEMERAL, "Acme::UPT::Goal"], &[]);
        assert_only_runtime(&ran, expected);
        let again = ran.stdout.matches("configure  ok (again)\n").count();
        assert_eq!(again, 2, "{}", ran.show());
        let missing = "Acme-UPT-Goal-1.00  configure  missing: Acme::UPT::Extra\n";
        assert!(ran.stdout.contains(missing), "{}", ran.show());
    }
}

#[test]
fn what_is_kept_is_only_tested_again_if_asked_for() {
    const RETEST: &str = "--retest-on-promotion";
    let Some(mirror) = TestMirror::new("ephemeral-retest", &ephemeral_dists()) else {
        return;
    };
    for (n, (args, tested)) in [
        (&["install", EPHEMERAL][..], 1),
        (&["install", EPHEMERAL, RETEST], 2),
        (&["installdeps", EPHEMERAL], 1),
        (&["installdeps", EPHEMERAL, RETEST], 2),
        (&["install", EPHEMERAL, RETEST, "-n"], 0),
    ]
    .into_iter()
    .enumerate()
    {
        // For the tests of the one, the other is there first. Those of that need `Tst`.
        let specs = match args[0] {
            "install" => &["Acme::UPT::Run", "Acme::UPT::Shared"][..],
            _ => &["Acme::UPT::Goal", "Acme::UPT::Second"],
        };
        let ran = mirror.run(&format!("retest-{n}"), &[args, specs].concat(), &[]);
        assert_only_runtime(&ran, &["Deep", "Run", "Shared"]);
        let count = |line: &str| ran.stdout.matches(line).count();
        assert_eq!(
            count("Acme-UPT-Shared-1.00  test  ok\n"),
            tested,
            "{}",
            ran.show()
        );
        let skipped = count("Acme-UPT-Shared-1.00  test  skipped (passed before)\n");
        assert_eq!(skipped, usize::from(tested == 1), "{}", ran.show());
        let is_there = ran.steps("Tst").contains(&"install");
        assert_eq!(is_there, tested > 0, "{}", ran.show());
    }

    let ran = mirror.run("alone", &["install", RETEST, "Acme::UPT::Run"], &[]);
    assert_eq!(ran.code, Some(2), "{}", ran.show());
    assert!(ran.stderr.contains(EPHEMERAL), "{}", ran.show());
}

/// `Acme-UPT-Lib` has two modules. Another distribution has that installed for its tests.
fn two_module_dists() -> Vec<MockDist> {
    const NEW: &str = r#"{"test":{"requires":{"Acme::UPT::Lib":"1.00"}}}"#;
    const LIB: &str = r#"{"runtime":{"requires":{"Acme::UPT::Deep":"1.00"}}}"#;
    const COMPAT: &[(&str, &str)] = &[(
        "lib/Acme/UPT/Compat.pm",
        "package Acme::UPT::Compat;\nour $VERSION = '1.00';\n1;\n",
    )];
    vec![
        MockDist::new("Acme-UPT-Lib", "", LIB, PASSING).with_files(COMPAT),
        MockDist::new("Acme-UPT-Deep", "", "{}", PASSING),
        MockDist::new("Acme-UPT-Tool", "", NEW, PASSING),
    ]
}

/// Install `Acme::UPT::<leaf>` after that, where older ones of these are installed.
fn install_over_old(mirror: &TestMirror, leaf: &str) -> Ran {
    let spec = format!("Acme::UPT::{leaf}");
    let args = ["install", EPHEMERAL, "Acme::UPT::Tool", &spec];
    let (_, install_base) = mirror.command(mirror.tmp.path(), leaf, &args, &[]);
    let dir = install_base.join("lib/perl5/Acme/UPT");
    std::fs::create_dir_all(&dir).unwrap();
    for old in ["Lib", "Compat", "Deep"] {
        let text = format!("package Acme::UPT::{old};\nour $VERSION = '0.5';\n1;\n");
        std::fs::write(dir.join(format!("{old}.pm")), text).unwrap();
    }
    mirror.run(leaf, &args, &[])
}

/// Whether the older one of `leaf` is still what is installed.
fn is_old(ran: &Ran, leaf: &str) -> bool {
    let path = format!("lib/perl5/Acme/UPT/{leaf}.pm");
    let text = std::fs::read_to_string(ran.install_base.join(path)).unwrap();
    text.contains("'0.5'")
}

#[test]
fn what_is_kept_does_not_bring_a_conflict() {
    let mut dists = two_module_dists();
    let static_dist = |name, prereqs| MockDist::new(name, DIES, prereqs, PASSING).declares("1");
    dists.extend([
        // With another module of the distribution that would be kept.
        static_dist(
            "Acme-UPT-Beside",
            r#"{"runtime":{"requires":{"Acme::UPT::Lib":"0.5"},
                "conflicts":{"Acme::UPT::Compat":">= 1"}}}"#,
        ),
        // With what that needs in turn.
        static_dist(
            "Acme-UPT-Below",
            r#"{"runtime":{"requires":{"Acme::UPT::Lib":"0.5"},
                "conflicts":{"Acme::UPT::Deep":">= 1"}}}"#,
        ),
    ]);
    let Some(mirror) = TestMirror::new("ephemeral-conflict", &dists) else {
        return;
    };
    let ran = install_over_old(&mirror, "Beside");
    assert_only_runtime(&ran, &["Beside", "Compat", "Deep", "Lib", "Tool"]);
    for leaf in ["Lib", "Compat", "Deep"] {
        assert!(is_old(&ran, leaf), "{leaf}: {}", ran.show());
    }

    let ran = install_over_old(&mirror, "Below");
    assert_only_runtime(&ran, &["Below", "Compat", "Deep", "Lib", "Tool"]);
    for leaf in ["Lib", "Compat", "Deep"] {
        assert!(is_old(&ran, leaf), "{leaf}: {}", ran.show());
    }
}

/// `Acme-UPT-Wrap` and `Acme-UPT-Picky` are installed, and need `Acme-UPT-Lib`, which the
/// first tells the place of. An older version of that is there than the one that the tests of
/// `Acme-UPT-Tool` need.
#[test]
fn what_is_needed_in_turn_is_found_as_it_will_be_at_runtime() {
    macro_rules! needs {
        ($module:literal, $version:literal, $more:literal) => {
            concat!(
                r#"{"configure":{"requires":{"Acme::UPT::"#,
                $module,
                r#"":"0"}},"runtime":{"requires":{"Acme::UPT::"#,
                $module,
                r#"":""#,
                $version,
                r#""}}"#,
                $more,
                "}"
            )
        };
    }
    macro_rules! needs_not_old {
        ($module:literal) => {
            concat!(
                r#"{"configure":{"requires":{"Acme::UPT::"#,
                $module,
                r#"":"0"},"conflicts":{"Acme::UPT::Lib":"< 1"}},"runtime":{"requires":{"Acme::UPT::"#,
                $module,
                r#"":"0"}}}"#
            )
        };
    }
    macro_rules! wraps {
        ($name:literal) => {
            &[(
                concat!("lib/Acme/UPT/", $name, ".pm"),
                concat!(
                    "package Acme::UPT::",
                    $name,
                    ";\nour $VERSION = '1.00';\nrequire Acme::UPT::Lib;\n1;\n"
                ),
            )]
        };
    }
    const OLD: &str = r#"{"runtime":{"requires":{"Acme::UPT::Lib":"0.5"}}}"#;
    const ONLY_OLD: &str = r#"{"runtime":{"requires":{"Acme::UPT::Lib":">= 0.5, < 1"}}}"#;
    const NEW: &str = r#"{"runtime":{"requires":{"Acme::UPT::Lib":"1.00"}}}"#;
    const NOT_NEW: &str = r#"{"runtime":{"requires":{"Acme::UPT::Wrap":"0"},
        "conflicts":{"Acme::UPT::Lib":">= 1"}}}"#;
    const TOOL: &str = r#"{"test":{"requires":{"Acme::UPT::Lib":"1.00"}}}"#;
    // The older one is only ruled out by this, and not by what it needs.
    const MODERN: &str = r#"{"runtime":{"requires":{"Acme::UPT::Lib":"0.5"},
        "conflicts":{"Acme::UPT::Lib":"< 1"}}}"#;
    const LATE: &str = r#"{"configure":{"requires":{"Acme::UPT::Wrap":"0"}}}"#;
    const COMPAT: &[(&str, &str)] = &[(
        "lib/Acme/UPT/Compat.pm",
        "package Acme::UPT::Compat;\nour $VERSION = '1.00';\n1;\n",
    )];
    let dists = [
        MockDist::new("Acme-UPT-Lib", "", "{}", PASSING).with_files(COMPAT),
        MockDist::new("Acme-UPT-Tool", "", TOOL, PASSING),
        // These are installed before.
        MockDist::new("Acme-UPT-Wrap", "", OLD, &[]).with_files(wraps!("Wrap")),
        MockDist::new("Acme-UPT-Picky", "", ONLY_OLD, &[]).with_files(wraps!("Picky")),
        MockDist::new("Acme-UPT-Averse", "", NOT_NEW, &[]).with_files(wraps!("Averse")),
        MockDist::new("Acme-UPT-Broken", "", NEW, &[]).with_files(wraps!("Broken")),
        MockDist::new(
            "Acme-UPT-Outer",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Wrap":"0"}}}"#,
            &[],
        ),
        // This is only temporary.
        MockDist::new("Acme-UPT-Helper", "", NEW, &[]),
        MockDist::new(
            "Acme-UPT-Plain",
            linked!("Plain", "", "Acme::UPT::Wrap"),
            needs!("Wrap", "0", ""),
            &[],
        ),
        MockDist::new(
            "Acme-UPT-Far",
            linked!("Far", "", "Acme::UPT::Lib"),
            needs!("Outer", "0", ""),
            &[],
        ),
        MockDist::new(
            "Acme-UPT-OnPicky",
            linked!("OnPicky", "", "Acme::UPT::Picky"),
            needs!("Picky", "0", ""),
            &[],
        ),
        MockDist::new(
            "Acme-UPT-OnAverse",
            linked!("OnAverse", "", "Acme::UPT::Averse"),
            needs!("Averse", "0", ""),
            &[],
        ),
        MockDist::new(
            "Acme-UPT-OnBroken",
            linked!("OnBroken", "", "Acme::UPT::Broken"),
            needs!("Broken", "0", ""),
            &[],
        ),
        // That it needs the other at runtime is only known once it is configured.
        MockDist::new(
            "Acme-UPT-Late",
            linked!(
                "Late",
                "  PREREQ_PM => { 'Acme::UPT::Wrap' => 0 },",
                "Acme::UPT::Wrap"
            ),
            LATE,
            &[],
        )
        .dynamic(),
        // Their tests need the new one, or something that does.
        MockDist::new(
            "Acme-UPT-Tests",
            linked!("Tests", "", "Acme::UPT::Wrap"),
            needs!(
                "Wrap",
                "0",
                r#","test":{"requires":{"Acme::UPT::Lib":"1.00"}}"#
            ),
            PASSING,
        ),
        MockDist::new(
            "Acme-UPT-Helped",
            linked!("Helped", "", "Acme::UPT::Wrap"),
            needs!(
                "Wrap",
                "0",
                r#","test":{"requires":{"Acme::UPT::Helper":"0"}}"#
            ),
            PASSING,
        ),
        MockDist::new(
            "Acme-UPT-PickyTests",
            linked!("PickyTests", "", "Acme::UPT::Picky"),
            needs!(
                "Picky",
                "0",
                r#","test":{"requires":{"Acme::UPT::Lib":"1.00"}}"#
            ),
            PASSING,
        ),
        MockDist::new(
            "Acme-UPT-PickyHelped",
            linked!("PickyHelped", "", "Acme::UPT::Picky"),
            needs!(
                "Picky",
                "0",
                r#","test":{"requires":{"Acme::UPT::Helper":"0"}}"#
            ),
            PASSING,
        ),
        MockDist::new("Acme-UPT-Modern", "", MODERN, &[]),
        MockDist::new(
            "Acme-UPT-Modernized",
            linked!("Modernized", "", "Acme::UPT::Wrap"),
            needs!(
                "Wrap",
                "0",
                r#","test":{"requires":{"Acme::UPT::Modern":"0"}}"#
            ),
            PASSING,
        ),
        MockDist::new(
            "Acme-UPT-PickyModernized",
            linked!("PickyModernized", "", "Acme::UPT::Picky"),
            needs!(
                "Picky",
                "0",
                r#","test":{"requires":{"Acme::UPT::Modern":"0"}}"#
            ),
            PASSING,
        ),
        // It fails the first time already if it finds the wrong one, and it is only what it
        // needs at runtime that rules that out.
        MockDist::new(
            "Acme-UPT-OuterPicky",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Picky":"0"}}}"#,
            &[],
        ),
        MockDist::new(
            "Acme-UPT-Early",
            linked!(
                "Early",
                "  do { die 'wrong one' if Acme::UPT::Lib->VERSION >= 1; () },",
                "Acme::UPT::Picky"
            ),
            r#"{"configure":{"requires":{"Acme::UPT::Picky":"0"}},
                "runtime":{"requires":{"Acme::UPT::OuterPicky":"0"}}}"#,
            &[],
        ),
        // The same, but it is what it says about configuring it that rules out the older one.
        MockDist::new(
            "Acme-UPT-NotOld",
            linked!(
                "NotOld",
                "  do { die 'wrong one' if Acme::UPT::Lib->VERSION < 1; () },",
                "Acme::UPT::Wrap"
            ),
            needs_not_old!("Wrap"),
            &[],
        ),
        MockDist::new(
            "Acme-UPT-PickyNotOld",
            "  do { die 'not to be configured' },",
            needs_not_old!("Picky"),
            &[],
        ),
        MockDist::new(
            "Acme-UPT-RunsBroken",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Broken":"0"}}}"#,
            &[],
        )
        .with_files(&[(
            "lib/Acme/UPT/RunsBrokenPath.pm",
            "package Acme::UPT::RunsBrokenPath;\n1;\n",
        )]),
        // It would take either.
        MockDist::new(
            "Acme-UPT-Direct",
            linked!("Direct", ""),
            needs!("Lib", "0.5", ""),
            &[],
        ),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-in-turn", &dists) else {
        return;
    };
    const MISSING: &str = "without these, Acme::UPT::Lib (1.00) would be missing";
    const HELPER: &str =
        "Acme::UPT::Lib (1.00), which Acme-UPT-Helper-1.00 needs, would be missing";
    const NOT_OLD: &str = "Acme-UPT-PickyNotOld-1.00 cannot be built";
    const CONFLICT: &str = "Acme-UPT-Modern-1.00 would conflict with Acme::UPT::Lib (< 1)";
    const BROKEN: &str = "Acme-UPT-RunsBroken-1.00 would not work with what is installed: \
        Acme-UPT-Broken-1.00 needs Acme::UPT::Lib (1.00), which is installed as 0.5 and cannot \
        be replaced, because Acme-UPT-Picky-1.00 needs Acme::UPT::Lib (>= 0.5, < 1)";
    // What is there before, whether the older one is kept, and what is wrong.
    let cases = [
        ("Plain", &["Wrap"][..], true, None),
        ("Far", &["Outer", "Wrap"], true, None),
        ("OnPicky", &["Picky"], true, None),
        ("OnAverse", &["Wrap", "Averse"], true, None),
        ("Late", &["Wrap"], true, None),
        ("Tests", &["Wrap"], false, None),
        ("Helped", &["Wrap"], false, None),
        ("OnBroken", &["Broken"], false, None),
        ("PickyTests", &["Picky"], true, Some(MISSING)),
        ("PickyHelped", &["Picky"], true, Some(HELPER)),
        ("Direct", &["Wrap"], false, None),
        // Something else that is installed would not work anymore.
        ("Direct", &["Picky"], true, None),
        ("Direct", &["Wrap", "Averse"], true, None),
        ("Tests", &["Wrap", "Picky"], true, Some(MISSING)),
        ("Modernized", &["Wrap"], false, None),
        ("PickyModernized", &["Picky"], true, Some(CONFLICT)),
        ("Early", &["OuterPicky", "Picky"], true, None),
        ("NotOld", &["Wrap"], false, None),
        ("PickyNotOld", &["Picky"], true, Some(NOT_OLD)),
        ("RunsBroken", &["Broken"], false, None),
        ("RunsBroken", &["Broken", "Picky"], true, Some(BROKEN)),
    ];
    std::thread::scope(|scope| {
        for (leaf, before, stays_old, problem) in cases {
            let mirror = &mirror;
            scope.spawn(move || {
                let tag = format!("{leaf}-{}", before.join("-"));
                let specs: Vec<String> = before.iter().map(|b| format!("Acme::UPT::{b}")).collect();
                let mut args = vec!["install", "-n"];
                args.extend(specs.iter().map(String::as_str));
                let ran = mirror.run(&tag, &args, &[]);
                assert_eq!(ran.code, Some(0), "{tag}: {}", ran.show());
                for old in ["Lib", "Compat"] {
                    let path = format!("lib/perl5/Acme/UPT/{old}.pm");
                    let path = ran.install_base.join(path);
                    // It is read-only.
                    std::fs::remove_file(&path).unwrap();
                    let text = format!("package Acme::UPT::{old};\nour $VERSION = '0.5';\n1;\n");
                    std::fs::write(&path, text).unwrap();
                }

                let spec = format!("Acme::UPT::{leaf}");
                let args = ["install", EPHEMERAL, "Acme::UPT::Tool", &spec];
                let ran = mirror.run(&tag, &args, &[]);
                assert_eq!(is_old(&ran, "Lib"), stays_old, "{tag}: {}", ran.show());
                assert_eq!(is_old(&ran, "Compat"), stays_old, "{tag}");
                if let Some(problem) = problem {
                    assert_eq!(ran.code, Some(1), "{tag}: {}", ran.show());
                    assert!(ran.stderr.contains(problem), "{tag}: {}", ran.show());
                    assert!(!ran.installed(leaf), "{tag}: {}", ran.show());
                    return assert_removed(&ran);
                }
                let path = format!("{leaf}Path");
                let mut expected = vec!["Compat", "Lib", "Tool", leaf, &path];
                expected.extend(before);
                expected.sort();
                // This loads the one that has the place of the other.
                assert_only_runtime(&ran, &expected);
            });
        }
    });
}

#[test]
fn prerequisites_are_checked_without_what_is_hidden() {
    macro_rules! phases {
        ($more:literal) => {
            concat!(
                r#"{"runtime":{"requires":{"Acme::UPT::Lib":">= 0.5, < 1"}},"#,
                $more,
                "}"
            )
        };
    }
    const NEEDS_NEW: &str = phases!(r#""test":{"requires":{"Acme::UPT::Compat":"1.00"}}"#);
    const NEEDS_OLD: &str = phases!(r#""test":{"requires":{"Acme::UPT::Compat":"0.5"}}"#);
    const NOT_NEW: &str = phases!(r#""test":{"conflicts":{"Acme::UPT::Compat":">= 1"}}"#);
    const NOT_OLD: &str = phases!(r#""test":{"conflicts":{"Acme::UPT::Compat":"< 1"}}"#);
    const CONFIGURE: &str =
        phases!(r#""configure":{"requires":{"Acme::UPT::Lib":"0.5","Acme::UPT::Compat":"1.00"}}"#);
    const FINDS_OLD: &[(&str, &str)] = &[(
        "old.t",
        "use Acme::UPT::Compat;\n\
         print qq(1..1\\n), Acme::UPT::Compat->VERSION < 1 ? '' : 'not ', qq(ok 1\\n);\n",
    )];
    let static_dist = |name, prereqs| MockDist::new(name, DIES, prereqs, FINDS_OLD).declares("1");
    let mut dists = two_module_dists();
    dists.extend([
        MockDist::new("Acme-UPT-Script", "", NEEDS_NEW, PASSING),
        static_dist("Acme-UPT-Native", NEEDS_NEW),
        MockDist::new("Acme-UPT-ScriptNotOld", "", NOT_OLD, PASSING),
        static_dist("Acme-UPT-NativeNotOld", NOT_OLD),
        // It is not even configured.
        MockDist::new("Acme-UPT-Early", DIES, CONFIGURE, PASSING),
        MockDist::new("Acme-UPT-ScriptOld", "", NEEDS_OLD, FINDS_OLD),
        static_dist("Acme-UPT-NativeOld", NEEDS_OLD),
        static_dist("Acme-UPT-NativeNotNew", NOT_NEW),
    ]);
    let Some(mirror) = TestMirror::new("ephemeral-view", &dists) else {
        return;
    };
    const MISSING: &str = "Acme::UPT::Compat (1.00) would be missing";
    const CONFLICT: &str = "it would conflict with Acme::UPT::Compat";
    let cases = [
        ("Script", Some(MISSING)),
        ("Native", Some(MISSING)),
        ("ScriptNotOld", Some(CONFLICT)),
        ("NativeNotOld", Some(CONFLICT)),
        ("Early", Some(MISSING)),
        ("ScriptOld", None),
        ("NativeOld", None),
        ("NativeNotNew", None),
    ];
    std::thread::scope(|scope| {
        for (leaf, problem) in cases {
            let mirror = &mirror;
            scope.spawn(move || {
                let ran = install_over_old(mirror, leaf);
                assert!(is_old(&ran, "Lib") && is_old(&ran, "Compat"), "{leaf}");
                let Some(problem) = problem else {
                    let mut all = ["Compat", "Deep", "Lib", "Tool", leaf];
                    all.sort();
                    return assert_only_runtime(&ran, &all);
                };
                assert_eq!(ran.code, Some(1), "{leaf}: {}", ran.show());
                let start = format!("Acme-UPT-{leaf}-1.00 cannot be built: ");
                assert!(ran.stderr.contains(&start), "{leaf}: {}", ran.show());
                assert!(ran.stderr.contains(problem), "{leaf}: {}", ran.show());
                assert!(!ran.installed(leaf), "{leaf}: {}", ran.show());
                assert_removed(&ran);
            });
        }
    });
}

/// Two distributions have the same module, in different directories, and both are temporary.
/// Installing the one that it is from for good must not have the other one found.
#[test]
fn another_temporary_copy_of_what_is_kept_is_not_found() {
    const BOTH: &str = r#"{"test":{"requires":{"Acme::UPT::Front":"1.00","Acme::UPT::Rear":"0"}}}"#;
    const NEEDS: &str = r#"{"configure":{"requires":{"Acme::UPT::Front":"0"}},
        "runtime":{"requires":{"Acme::UPT::Front":"0"}}}"#;
    const WRAPPED: &str = r#"{"configure":{"requires":{"Acme::UPT::Wrap":"0"}},
        "runtime":{"requires":{"Acme::UPT::Wrap":"0"}},
        "test":{"requires":{"Acme::UPT::Front":"1.00"}}}"#;
    macro_rules! remembers {
        ($name:literal, $loads:literal) => {
            concat!(
                "  do { require ",
                $loads,
                "; open my $f, '>', 'lib/Acme/UPT/",
                $name,
                "Path.pm' or die;\n    print $f \"package Acme::UPT::",
                $name,
                "Path;\n-f '$INC{'Acme/UPT/Front.pm'}' or die 'gone';\n1;\n\"; close $f; () },"
            )
        };
    }
    let dists = [
        MockDist::new(
            "Acme-UPT-Front",
            "  PM => { 'lib/Acme/UPT/Front.pm' => '$(INST_ARCHLIB)/Acme/UPT/Front.pm' },",
            ONLY_EUMM,
            PASSING,
        ),
        MockDist::new("Acme-UPT-Rear", "", ONLY_EUMM, PASSING).with_files(&[(
            "lib/Acme/UPT/Front.pm",
            "package Acme::UPT::Front;\nour $VERSION = '1.00';\nsub from { 'Rear' }\n1;\n",
        )]),
        MockDist::new("Acme-UPT-Tool", "", BOTH, PASSING),
        MockDist::new(
            "Acme-UPT-Wrap",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Front":"0.5"}}}"#,
            &[],
        )
        .with_files(&[(
            "lib/Acme/UPT/Wrap.pm",
            "package Acme::UPT::Wrap;\nour $VERSION = '1.00';\nrequire Acme::UPT::Front;\n1;\n",
        )]),
        MockDist::new(
            "Acme-UPT-Direct",
            remembers!("Direct", "Acme::UPT::Front"),
            NEEDS,
            PASSING,
        ),
        // Not even the first time that it is configured.
        MockDist::new(
            "Acme-UPT-Picky",
            concat!(
                remembers!("Picky", "Acme::UPT::Front"),
                " do { die 'the wrong one' if Acme::UPT::Front->can('from'); () },"
            ),
            NEEDS,
            PASSING,
        ),
        // This one needs the newer one for its tests.
        MockDist::new(
            "Acme-UPT-InTurn",
            remembers!("InTurn", "Acme::UPT::Wrap"),
            WRAPPED,
            PASSING,
        ),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-copies", &dists) else {
        return;
    };
    for (leaf, before) in [
        ("Direct", None),
        ("Picky", None),
        ("InTurn", Some("Acme::UPT::Wrap")),
    ] {
        let spec = format!("Acme::UPT::{leaf}");
        let args = ["install", EPHEMERAL, "Acme::UPT::Tool", &spec];
        let (_, install_base) = mirror.command(mirror.tmp.path(), leaf, &args, &[]);
        let arch = Command::new("perl")
            .args(["-MConfig", "-e", "print $Config{archname}"])
            .output()
            .unwrap();
        let arch = String::from_utf8(arch.stdout).unwrap();
        let front = install_base.join(format!("lib/perl5/{arch}/Acme/UPT/Front.pm"));
        std::fs::create_dir_all(front.parent().unwrap()).unwrap();
        let old = "package Acme::UPT::Front;\nour $VERSION = '0.5';\n1;\n";
        std::fs::write(&front, old).unwrap();
        if let Some(before) = before {
            let ran = mirror.run(leaf, &["install", "-n", before], &[]);
            assert_eq!(ran.code, Some(0), "{}", ran.show());
        }
        let ran = mirror.run(leaf, &args, &[]);
        let path = format!("{leaf}Path");
        let mut expected = vec!["Tool", leaf, &path];
        expected.extend(before.map(|_| "Wrap"));
        expected.sort();
        assert_only_runtime(&ran, &expected);
        let done = |line: &str| ran.stdout.matches(line).count();
        for temporary in ["Front", "Rear"] {
            let line = format!("Acme-UPT-{temporary}-1.00  install  ok (ephemeral)\n");
            assert_eq!(done(&line), 1, "{}", ran.show());
        }
        // Only the one that the module is from is kept.
        assert_eq!(done("Acme-UPT-Front-1.00  install  ok\n"), 1);
        assert_eq!(done("Acme-UPT-Rear-1.00  install  ok\n"), 0);
        let kept = std::fs::read_to_string(&front).unwrap();
        assert!(kept.contains("'1.00'") && !kept.contains("Rear"), "{kept}");
    }
}

#[test]
fn configure_conflicts_in_a_cpanfile_count_for_what_is_kept() {
    const TOOL: &str = r#"{"test":{"requires":{"Acme::UPT::Lib":"1.00"}}}"#;
    let dists = [
        MockDist::new("Acme-UPT-Lib", "", "{}", PASSING),
        MockDist::new("Acme-UPT-Tool", "", TOOL, PASSING),
        MockDist::new(
            "Acme-UPT-Wrap",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Lib":"0.5"}}}"#,
            &[],
        ),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-file-conflict", &dists) else {
        return;
    };
    let app = MockDist::new(
        "Acme-UPT-App",
        "  do { require Acme::UPT::Lib; die 'wrong one' if Acme::UPT::Lib->VERSION < 1; () },",
        ONLY_EUMM,
        &[],
    );
    let dir = local_dist(&mirror.tmp.path().join("local"), &app);
    let cpanfile = "requires 'Acme::UPT::Wrap';\n\
        on configure => sub { requires 'Acme::UPT::Tool'; conflicts 'Acme::UPT::Lib', '< 1' };\n";
    std::fs::write(dir.join("cpanfile"), cpanfile).unwrap();
    let ran = mirror.run("app", &["install", "-n", "Acme::UPT::Wrap"], &[]);
    let lib = ran.install_base.join("lib/perl5/Acme/UPT/Lib.pm");
    std::fs::remove_file(&lib).unwrap();
    let old = "package Acme::UPT::Lib;\nour $VERSION = '0.5';\n1;\n";
    std::fs::write(&lib, old).unwrap();
    let ran = mirror.run_in(&dir, "app", &["installdeps", EPHEMERAL, "."], &[]);
    assert_only_runtime(&ran, &["Lib", "Wrap"]);
    assert!(!is_old(&ran, "Lib"), "{}", ran.show());
}

#[test]
fn what_is_kept_for_something_respects_what_that_needs() {
    const TOOL: &str =
        r#"{"test":{"requires":{"Acme::UPT::Lib":"1.00","Acme::UPT::Pair":"1.00"}}}"#;
    // Either version of the other is good enough for it.
    const PAIR: &str = r#"{"runtime":{"requires":{"Acme::UPT::Lib":"0.5"}}}"#;
    const RANGE: &str =
        r#"{"runtime":{"requires":{"Acme::UPT::Pair":"0.5","Acme::UPT::Lib":">= 0.5, < 1"}}}"#;
    const CONFLICT: &str = r#"{"runtime":{"requires":{"Acme::UPT::Pair":"0.5"},
        "conflicts":{"Acme::UPT::Lib":">= 1"}}}"#;
    // It is not there yet, so it is installed for it as usual, and needs the other.
    const FRESH: &str = r#"{"runtime":{"requires":{"Acme::UPT::New":"0"},
        "conflicts":{"Acme::UPT::Lib":">= 1"}}}"#;
    let dists = [
        MockDist::new("Acme-UPT-Lib", "", "{}", PASSING),
        MockDist::new("Acme-UPT-Pair", "", PAIR, PASSING),
        MockDist::new("Acme-UPT-New", "", PAIR, PASSING),
        MockDist::new("Acme-UPT-Tool", "", TOOL, PASSING),
        MockDist::new("Acme-UPT-Range", "", RANGE, PASSING),
        MockDist::new("Acme-UPT-Conflict", "", CONFLICT, PASSING),
        MockDist::new("Acme-UPT-Fresh", "", FRESH, PASSING),
        MockDist::new(
            "Acme-UPT-Either",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Pair":"0.5"}}}"#,
            PASSING,
        ),
    ];
    let Some(mirror) = TestMirror::new("ephemeral-enclosing", &dists) else {
        return;
    };
    for (leaf, more, pair_is_old, lib_is_old) in [
        ("Range", None, false, true),
        ("Conflict", None, false, true),
        ("Fresh", Some("New"), true, true),
        // Nothing speaks against either.
        ("Either", None, false, false),
    ] {
        let spec = format!("Acme::UPT::{leaf}");
        let args = ["install", EPHEMERAL, "Acme::UPT::Tool", &spec];
        let (_, install_base) = mirror.command(mirror.tmp.path(), leaf, &args, &[]);
        let dir = install_base.join("lib/perl5/Acme/UPT");
        std::fs::create_dir_all(&dir).unwrap();
        for old in ["Lib", "Pair"] {
            let text = format!("package Acme::UPT::{old};\nour $VERSION = '0.5';\n1;\n");
            std::fs::write(dir.join(format!("{old}.pm")), text).unwrap();
        }
        let ran = mirror.run(leaf, &args, &[]);
        let mut expected = vec!["Lib", "Pair", "Tool", leaf];
        expected.extend(more);
        expected.sort();
        assert_only_runtime(&ran, &expected);
        assert_eq!(is_old(&ran, "Pair"), pair_is_old, "{leaf}: {}", ran.show());
        assert_eq!(is_old(&ran, "Lib"), lib_is_old, "{leaf}: {}", ran.show());
    }
}

/// What the mock CPAN Testers does with a report.
#[derive(Clone, Copy)]
enum Answer {
    Accept,
    Status(&'static str, &'static str),
    /// It takes the report, but there is no answer.
    HangUp,
    /// The same as these, but only after a while.
    AcceptLate,
    HangUpLate,
}

/// A mock CPAN Testers.
struct Testers {
    port: u16,
    /// The reports that it got.
    got: Arc<Mutex<Vec<Value>>>,
    /// What it does with the next ones. After that, it accepts them.
    answers: Arc<Mutex<Vec<Answer>>>,
}

impl Testers {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let testers = Testers {
            port: listener.local_addr().unwrap().port(),
            got: Arc::default(),
            answers: Arc::default(),
        };
        let (got, answers) = (testers.got.clone(), testers.answers.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (mut head, mut body) = (String::new(), Vec::new());
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                while reader.read_line(&mut head).unwrap() > 2 {
                    let line = head.lines().last().unwrap().to_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                assert!(head.starts_with("POST /v3/report HTTP/1.1"), "{head}");
                body.resize(length, 0);
                reader.read_exact(&mut body).unwrap();
                let mut got = got.lock().unwrap();
                got.push(serde_json::from_slice(&body).unwrap());
                let mut answers = answers.lock().unwrap();
                let answer = match answers.is_empty() {
                    true => Answer::Accept,
                    false => answers.remove(0),
                };
                if matches!(answer, Answer::AcceptLate | Answer::HangUpLate) {
                    std::thread::sleep(std::time::Duration::from_millis(700));
                }
                let id = format!("{{\"id\":\"id-{}\"}}", got.len());
                let json = "application/json";
                match answer {
                    Answer::Accept | Answer::AcceptLate => {
                        respond(&mut stream, "201 Created", json, id.as_bytes())
                    }
                    Answer::Status(status, body) => {
                        respond(&mut stream, status, json, body.as_bytes());
                    }
                    Answer::HangUp | Answer::HangUpLate => {}
                }
            }
        });
        testers
    }

    /// `<leaf> <grade>` of each report that it got.
    fn grades(&self) -> Vec<String> {
        self.got.lock().unwrap().iter().map(grade).collect()
    }

    /// A config to use it with.
    fn config(&self, more: &str) -> String {
        let url = format!("http://127.0.0.1:{}/", self.port);
        format!("[cpantesters]\nemail = \"me@example.com\"\napi-base-url = \"{url}\"\n{more}\n")
    }
}

fn grade(report: &Value) -> String {
    let name = report["distribution"]["name"].as_str().unwrap();
    let leaf = name.rsplit('-').next().unwrap();
    format!("{leaf} {}", report["result"]["grade"].as_str().unwrap())
}

impl TestMirror {
    /// Like [`run`](Self::run), with `config` in the config.
    fn run_with(&self, tag: &str, config: &str, args: &[&str], env: &[(&str, &str)]) -> Ran {
        let (mut cmd, install_base) = self.command(self.tmp.path(), tag, args, env);
        let path = self.tmp.path().join(format!("config-{tag}.toml"));
        let before = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{before}\n{config}")).unwrap();
        Ran::new(cmd.output().expect("run upt cpan"), install_base)
    }

    /// Run `upt cpantesters submit` with `config`.
    fn submit(&self, config: &str, paths: &[&Path]) -> Ran {
        // One for each, as some run at the same time.
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let file = self.tmp.path().join(format!("submit-{n}.toml"));
        std::fs::write(&file, config).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        cmd.arg("--config")
            .arg(&file)
            .args(["cpantesters", "submit"]);
        cmd.args(paths)
            .env("XDG_CACHE_HOME", self.tmp.path().join("cache-submit"))
            .env("HOME", self.tmp.path())
            .env("PERL5LIB", "/somewhere/else")
            // It does not take a perl.
            .env("PATH", "/nonexistent");
        Ran::new(cmd.output().expect("run upt cpantesters"), PathBuf::new())
    }
}

/// The reports in a run directory, by the name of their file.
fn saved_reports(ran: &Ran) -> Vec<(PathBuf, Value)> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&ran.run_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_str().unwrap().ends_with(".report.json"))
        .collect();
    paths.sort();
    let read = |path: PathBuf| {
        let value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        (path, value)
    };
    paths.into_iter().map(read).collect()
}

fn saved_grades(ran: &Ran) -> Vec<String> {
    let all = saved_reports(ran);
    all.iter()
        .map(|(_, saved)| grade(&saved["report"]))
        .collect()
}

/// One that needs another, and those that end in each other way.
fn reported_dists() -> Vec<MockDist> {
    const NEEDS_DEP: &str = r#"{"runtime":{"requires":{"Acme::UPT::Dep":"0.5"}}}"#;
    const FAILS: &[(&str, &str)] = &[("no.t", "print qq(1..1\\nnot ok 1\\n);\n")];
    let plain = |name| MockDist::new(name, "", ONLY_EUMM, PASSING);
    let static_dist = |name, prereqs| MockDist::new(name, DIES, prereqs, PASSING).declares("1");
    vec![
        MockDist::new("Acme-UPT-Goal", "", NEEDS_DEP, PASSING),
        plain("Acme-UPT-Dep"),
        MockDist::new("Acme-UPT-Fails", "", ONLY_EUMM, FAILS),
        MockDist::new("Acme-UPT-Untested", "", ONLY_EUMM, &[]),
        MockDist::new("Acme-UPT-Dies", "  die('Oops'),", ONLY_EUMM, PASSING),
        MockDist::new(
            "Acme-UPT-Platform",
            "  do { print qq(OS unsupported\\n); exit 0 },",
            ONLY_EUMM,
            PASSING,
        ),
        MockDist::new("Acme-UPT-Quits", "  exit(0),", ONLY_EUMM, PASSING),
        MockDist::new(
            "Acme-UPT-Newer",
            "  do { eval 'use 5.999; 1' or die $@; () },",
            ONLY_EUMM,
            PASSING,
        ),
        MockDist::new("Acme-UPT-Unbuilt", "", ONLY_EUMM, PASSING).with_files(&[(
            "Makefile.PL",
            "open my $f, '>', 'Makefile'; print $f qq(all:\\n\\t\\@echo cc: error; exit 1\\n);\n",
        )]),
        static_dist("Acme-UPT-Native", "{}"),
        static_dist(
            "Acme-UPT-NativeNewer",
            r#"{"runtime":{"requires":{"perl":"5.999"}}}"#,
        ),
        MockDist::new(
            "Acme-UPT-NeedsFails",
            "",
            r#"{"runtime":{"requires":{"Acme::UPT::Fails":"0"}}}"#,
            PASSING,
        ),
    ]
}

#[test]
fn only_what_was_to_be_tested_is_reported() {
    let Some(mirror) = TestMirror::new("report-matrix", &reported_dists()) else {
        return;
    };
    let both = &["Dep pass", "Goal pass"][..];
    std::thread::scope(|scope| {
        for (n, (args, expected)) in [
            (&["install"][..], both),
            (&["install", "-n"], &[]),
            (&["test"], both),
            (&["test", "-n"], &["Goal pass"]),
        ]
        .into_iter()
        .enumerate()
        {
            let mirror = &mirror;
            scope.spawn(move || {
                for (option, sent) in [("--report", true), ("--save-report", false)] {
                    let testers = Testers::new();
                    let tag = format!("matrix-{n}{option}");
                    let args = [args, &[option, "Acme::UPT::Goal"]].concat();
                    let ran = mirror.run_with(&tag, &testers.config(""), &args, &[]);
                    assert_eq!(ran.code, Some(0), "{}", ran.show());
                    assert_eq!(saved_grades(&ran), expected, "{}", ran.show());
                    let sent = if sent { expected } else { &[] };
                    assert_eq!(testers.grades(), sent, "{}", ran.show());

                    // What is there already is not tested, unless that is what this is for.
                    let ran = mirror.run_with(&tag, &testers.config(""), &args, &[]);
                    assert_eq!(ran.code, Some(0), "{}", ran.show());
                    let again = match args[0] {
                        "test" => &["Goal pass"][..],
                        _ => &[],
                    };
                    assert_eq!(saved_grades(&ran), again, "{}", ran.show());
                }
            });
        }
    });
}

#[test]
fn the_config_can_enable_reports() {
    let Some(mirror) = TestMirror::new("report-config", &reported_dists()) else {
        return;
    };
    for (n, (config, option, saved, sent)) in [
        ("", "-v", 0, 0),
        ("report = \"off\"", "--save-report", 1, 0),
        ("report = \"save\"", "-v", 1, 0),
        ("report = \"save\"", "--report", 1, 1),
        ("report = \"save\"", "--no-report", 0, 0),
        ("report = \"submit\"", "-v", 1, 1),
        ("report = \"submit\"", "--save-report", 1, 0),
        ("report = \"submit\"", "--no-report", 0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let testers = Testers::new();
        let args = ["test", option, "Acme::UPT::Dep"];
        let ran = mirror.run_with(&format!("c{n}"), &testers.config(config), &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert_eq!(saved_reports(&ran).len(), saved, "{}", ran.show());
        assert_eq!(testers.grades().len(), sent, "{}", ran.show());
    }
    // It is not for `installdeps`, and local directories are not from CPAN.
    let testers = Testers::new();
    let config = testers.config("report = \"submit\"");
    let args = ["installdeps", "Acme::UPT::Goal"];
    let ran = mirror.run_with("deps", &config, &args, &[]);
    assert_eq!(ran.steps("Dep").last(), Some(&"install"), "{}", ran.show());
    let dir = local_dist(mirror.tmp.path(), &reported_dists()[1]);
    let dir = format!("{}/", dir.display());
    let ran = mirror.run_with("local", &config, &["test", &dir], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(testers.grades().is_empty(), "{}", ran.show());
}

#[test]
fn smoking_tells_every_step_and_reports() {
    let Some(mirror) = TestMirror::new("smoke", &probe_dists()) else {
        return;
    };
    let both = &["ProbeDep pass", "Probe pass"][..];
    let target = &["Probe pass"][..];
    let configured = "[cpan]\nsmoke = true\ninteractive = true";
    let set: &[(&str, &str)] = &[
        ("AUTOMATED_TESTING", "0"),
        ("AUTHOR_TESTING", "mine"),
        ("EXTENDED_TESTING", ""),
    ];
    // The variables, as `probe_dists` has them, and the reports that are made and sent.
    let (smoke, not) = ("1 1 1 - - - EOF", "1 1 - - - - EOF");
    let cases = [
        ("install", "", &["--smoke"][..], &[][..], smoke, both, both),
        ("install", "", &["--smoke", "-n"], &[], smoke, &[], &[]),
        ("test", "", &["--smoke"], &[], smoke, both, both),
        ("test", "", &["--smoke", "-n"], &[], smoke, target, target),
        (
            "test",
            "",
            &["--smoke", "--save-report"],
            &[],
            smoke,
            both,
            &[],
        ),
        (
            "test",
            "",
            &["--smoke"],
            set,
            "1 1 1 mine -  EOF",
            both,
            both,
        ),
        // The others do not imply it, and leave the variable alone.
        ("test", "", &["--report"], &[], not, both, both),
        ("test", "", &["--non-interactive"], &[], not, &[], &[]),
        (
            "test",
            "",
            &["--report"],
            set,
            "1 1 0 mine -  EOF",
            both,
            both,
        ),
        ("install", configured, &[], &[], smoke, both, both),
        ("test", configured, &["--no-report"], &[], smoke, &[], &[]),
        (
            "test",
            configured,
            &["--no-smoke", "--non-interactive"],
            &[],
            not,
            &[],
            &[],
        ),
        // This is not for smoking.
        (
            "installdeps",
            configured,
            &["--non-interactive"],
            &[],
            not,
            &[],
            &[],
        ),
    ];
    std::thread::scope(|scope| {
        for (n, (command, config, flags, env, expected, saved, sent)) in
            cases.into_iter().enumerate()
        {
            let mirror = &mirror;
            scope.spawn(move || {
                let testers = Testers::new();
                let config = testers.config(config);
                let args = [&[command, "Acme::UPT::Probe"], flags].concat();
                let ran = mirror.run_with(&format!("smoke-{n}"), &config, &args, env);
                let case = format!("{args:?} {config}: {}", ran.show());
                assert_eq!(ran.code, Some(0), "{case}");
                assert_eq!(saved_grades(&ran).len(), saved.len(), "{case}");
                assert_eq!(testers.grades(), sent, "{case}");

                let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
                let no_test = flags.contains(&"-n");
                for dist in ["ProbeDep", "Probe"] {
                    for step in ["configure", "build", "test", "install"] {
                        let is_target = dist == "Probe";
                        let runs = match (is_target, command, step) {
                            (true, "installdeps", _) => false,
                            (true, "test", "install") => false,
                            (true, "test", "test") => true,
                            (_, _, "test") => !no_test,
                            _ => true,
                        };
                        let start = format!("probe {dist} {step}: ");
                        let found: Vec<&str> = log
                            .lines()
                            .filter_map(|line| line.strip_prefix(&start))
                            .collect();
                        // `make` does some of it again in later steps.
                        assert_eq!(!found.is_empty(), runs, "{dist} {step}: {case}");
                        for line in found {
                            assert_eq!(line, expected, "{dist} {step}: {case}");
                        }
                    }
                }
                for (_, saved) in saved_reports(&ran) {
                    let variables = &saved["report"]["environment"]["system"]["variables"];
                    let value = expected.split(' ').nth(2).filter(|value| *value != "-");
                    assert_eq!(variables["AUTOMATED_TESTING"].as_str(), value, "{case}");
                }

                if n == 0 {
                    // It does not imply `--reinstall`.
                    let ran = mirror.run_with(&format!("smoke-{n}"), "", &args, env);
                    assert_eq!(ran.code, Some(0), "{}", ran.show());
                    assert!(ran.steps("Probe").iter().all(|step| *step != "test"));
                    assert!(saved_grades(&ran).is_empty(), "{}", ran.show());
                }
            });
        }
    });
}

#[test]
fn reports_have_the_grade_of_how_it_ended() {
    let Some(mirror) = TestMirror::new("report-grades", &reported_dists()) else {
        return;
    };
    for (leaf, code, expected, output) in [
        ("Fails", 1, &["Fails fail"][..], "test"),
        ("Untested", 0, &["Untested unknown"], "test"),
        ("Dies", 1, &["Dies unknown"], "configure"),
        ("Platform", 1, &["Platform na"], "configure"),
        ("Quits", 1, &[], ""),
        ("Newer", 1, &["Newer na"], "configure"),
        ("Unbuilt", 1, &["Unbuilt unknown"], "build"),
        ("Native", 0, &["Native pass"], "test"),
        ("NativeNewer", 1, &["NativeNewer na"], "configure"),
        // It did not get to be tested, and that says nothing about it.
        ("NeedsFails", 1, &["Fails fail"], "test"),
    ] {
        let spec = format!("Acme::UPT::{leaf}");
        let ran = mirror.run(leaf, &["install", "--save-report", &spec], &[]);
        assert_eq!(ran.code, Some(code), "{leaf}: {}", ran.show());
        assert_eq!(saved_grades(&ran), expected, "{leaf}: {}", ran.show());
        for (_, saved) in saved_reports(&ran) {
            let found = saved["report"]["result"]["output"].as_object().unwrap();
            // It is the last one.
            assert_eq!(
                found.keys().next_back().unwrap(),
                output,
                "{leaf}: {found:?}"
            );
        }
        // It ends like it would without a report.
        let without = mirror.run(&format!("{leaf}-not"), &["install", &spec], &[]);
        assert_eq!(without.code, ran.code, "{leaf}: {}", without.show());
        assert_eq!(ran.installed(leaf), without.installed(leaf), "{leaf}");
    }
}

#[test]
fn a_report_has_what_it_takes_and_no_secrets() {
    const TALKS: &[(&str, &str)] = &[(
        "talks.t",
        "print qq(1..1\\nok 1\\n);\n\
         print STDERR qq(# $ENV{UPT_IT_TOKEN} at http://me:hunter22\\@example.com/\\n);\n\
         print STDERR qq(# $ENV{PERL_SESSION_ID}, Cookie: id=ch0c0late\\n);\n",
    )];
    const NEEDS: &str = r#"{"configure":{"requires":{"ExtUtils::MakeMaker":"0"}},
        "test":{"requires":{"Acme::UPT::Dep":"0.5"}},
        "runtime":{"requires":{"strict":"0","perl":"5.006"}}}"#;
    let dists = [
        MockDist::new("Acme-UPT-Talks", "", NEEDS, TALKS),
        MockDist::new("Acme-UPT-Dep", "", ONLY_EUMM, PASSING),
    ];
    let Some(mirror) = TestMirror::new("report-content", &dists) else {
        return;
    };
    // It must not take any of these, which a new perl does not have.
    let (_, install_base) = mirror.command(mirror.tmp.path(), "content", &["test", "x"], &[]);
    for module in [
        "CPAN/Reporter.pm",
        "CPAN/Testers/Report.pm",
        "Metabase/Fact.pm",
        "Test/Reporter.pm",
        "App/cpanminus/reporter.pm",
        "JSON.pm",
        "LWP/UserAgent.pm",
    ] {
        let path = install_base.join("lib/perl5").join(module);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "die 'not to be used';\n").unwrap();
    }
    let testers = Testers::new();
    let env = [
        ("UPT_IT_TOKEN", "s3cr3t-value"),
        (
            "PERL_MM_SHEBANG",
            "https://you:pa55w0rd@example.com/ s3cr3t-value",
        ),
        ("PERL_API_COOKIE", "c00kie-value"),
        ("PERL_SESSION_ID", "sess10n-value"),
        ("INTEGRATION_TEST_COOKIE", "t3st-value"),
        ("PERL_UPT_IT", "arbitrary-value"),
        ("UPT_IT_UNRELATED", "unrelated-value"),
        ("PERL_CPANM_OPT", "--mirror https://private.example/"),
        ("AUTOMATED_TESTING", "1"),
    ];
    let config = testers.config("name = \"Me\"");
    let args = ["test", "--report", "Acme::UPT::Talks"];
    let ran = mirror.run_with("content", &config, &args, &env);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert_eq!(testers.grades(), ["Dep pass", "Talks pass"]);
    assert!(
        ran.stdout
            .contains("Acme-UPT-Talks-1.00  report  PASS submitted (id-2)\n")
    );

    let sent = testers.got.lock().unwrap()[1].clone();
    let (path, saved) = saved_reports(&ran).pop().unwrap();
    let mut expected = saved["report"].clone();
    expected["reporter"] = serde_json::json!({"name": "Me", "email": "me@example.com"});
    assert_eq!(sent, expected);
    // Who it is from is not for the file.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("me@example.com"), "{text}");
    let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
    for (secret, is_logged) in [
        ("s3cr3t", true),
        ("hunter22", true),
        ("sess10n", true),
        ("ch0c0late", true),
        ("pa55w0rd", false),
        ("c00kie", false),
        ("t3st-value", false),
        ("arbitrary", false),
        ("unrelated", false),
        ("private.example", false),
    ] {
        assert!(!text.contains(secret), "{secret}: {text}");
        // The logs are only here.
        assert_eq!(log.contains(secret), is_logged, "{secret}");
    }
    assert_eq!(saved["release"]["author"], "ACME");
    assert_eq!(saved["release"]["archive"], "Acme-UPT-Talks-1.00.tar.gz");
    let environment = &sent["environment"];
    let perl = |code: &str| {
        let out = Command::new("perl")
            .args(["-MConfig", "-e", code])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let language = &environment["language"];
    assert_eq!(language["version"], perl("printf '%vd', $^V"));
    assert_eq!(language["archname"], perl("print $Config{archname}"));
    assert_eq!(environment["system"]["osname"], perl("print $^O"));
    let build = language["build"].as_str().unwrap();
    assert!(build.contains("Summary of my perl5"), "{build}");
    assert!(environment["toolchain"]["ExtUtils::MakeMaker"].is_string());
    let variables = &environment["system"]["variables"];
    assert_eq!(variables["AUTOMATED_TESTING"], "1");
    assert_eq!(variables["PERL_MM_SHEBANG"], "https://***@example.com/ ***");
    assert_eq!(variables["NONINTERACTIVE_TESTING"], "1");
    let prerequisites = sent["distribution"]["prerequisites"].as_array().unwrap();
    let dep = prerequisites
        .iter()
        .find(|p| p["name"] == "Acme::UPT::Dep")
        .unwrap();
    assert_eq!(dep["phase"], "test_requires");
    assert_eq!(
        (&dep["need"], &dep["have"]),
        (&"0.5".into(), &"1.00".into())
    );
    let result = &sent["result"];
    assert_eq!(result["tests"], 1);
    assert!(result["duration"].as_f64().unwrap() > 0.0);
    let output = result["output"]["test"].as_str().unwrap();
    assert!(
        output.contains("# *** at http://***@example.com/"),
        "{output}"
    );
}

#[test]
fn a_problem_with_reports_does_not_change_how_it_ends() {
    let Some(mirror) = TestMirror::new("report-problems", &reported_dists()) else {
        return;
    };
    let refused = "{\"errors\":[{\"message\":\"Bad\",\"path\":\"/report\"}]}";
    for (n, (answer, message)) in [
        (
            Answer::Status("400 Bad Request", refused),
            "HTTP 400: Bad (/report)",
        ),
        (Answer::Status("503 Unavailable", "<html>"), "HTTP 503"),
        (Answer::HangUp, "it may have arrived or not"),
    ]
    .into_iter()
    .enumerate()
    {
        let testers = Testers::new();
        *testers.answers.lock().unwrap() = vec![answer; 2];
        let args = ["install", "--report", "Acme::UPT::Goal"];
        let ran = mirror.run_with(&format!("p{n}"), &testers.config(""), &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(ran.installed("Goal") && ran.installed("Dep"));
        assert!(ran.stderr.contains(message), "{}", ran.show());
        assert!(!ran.stdout.contains("submitted"), "{}", ran.show());
        // They are still there, for another time.
        assert_eq!(saved_grades(&ran), ["Dep pass", "Goal pass"]);
        let again = mirror.submit(&testers.config(""), &[&ran.run_dir]);
        assert_eq!(again.code, Some(0), "{}", again.show());
        assert_eq!(again.stdout.matches(": submitted (id-").count(), 2);
        // Only then can it be there already.
        let twice = again.stderr.contains("may be there twice");
        assert_eq!(twice, n > 0, "{}", again.show());
    }
    // Nobody is there, or it is not known who this is.
    let nobody =
        "[cpantesters]\nemail = \"me@example.com\"\napi-base-url = \"http://127.0.0.1:1/\"";
    for (tag, config, message) in [
        ("nobody", nobody, "was not submitted"),
        (
            "unknown",
            "",
            "only saved, and not submitted: `email` is not set",
        ),
    ] {
        let args = ["test", "--report", "Acme::UPT::Dep"];
        let ran = mirror.run_with(tag, config, &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(ran.stderr.contains(message), "{}", ran.show());
        assert_eq!(saved_grades(&ran), ["Dep pass"], "{}", ran.show());
        // It was not sent, so there is nothing to warn about.
        let receipts = names_in(&ran.run_dir);
        assert!(!receipts.iter().any(|name| name.contains("submission")));
    }
}

#[test]
fn saved_reports_can_be_submitted_later() {
    let Some(mirror) = TestMirror::new("report-later", &reported_dists()) else {
        return;
    };
    let testers = Testers::new();
    let config = testers.config("");
    let args = ["test", "--save-report", "Acme::UPT::Goal"];
    let ran = mirror.run_with("later", &config, &args, &[("SMOKE_TESTING", "then")]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(testers.grades().is_empty());
    let saved = saved_reports(&ran);
    let texts: Vec<Vec<u8>> = saved
        .iter()
        .map(|(p, _)| std::fs::read(p).unwrap())
        .collect();
    let (dep, goal) = (&saved[0].0, &saved[1].0);
    let line = format!(
        "Acme-UPT-Dep-1.00  report  PASS saved in {}\n",
        dep.display()
    );
    assert!(ran.stdout.contains(&line), "{}", ran.show());

    // What is wrong with others does not matter for these.
    let broken = mirror.tmp.path().join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    let mut bad = Vec::new();
    for (name, change) in [
        ("grade", ("\"pass\"", "\"great\"")),
        ("version", ("\"version\": 1,", "\"version\": 2,")),
        ("format", ("upt-cpantesters-report", "other")),
        ("extra", ("\"created\"", "\"token\": \"x\",\n\"created\"")),
        (
            "release",
            (
                "\"distribution\": \"Acme-UPT-Dep\"",
                "\"distribution\": \"Moose\"",
            ),
        ),
        ("json", ("{", "[")),
    ] {
        let text = String::from_utf8(texts[0].clone()).unwrap();
        assert!(text.contains(change.0), "{name}");
        let path = broken.join(format!("{name}.json"));
        std::fs::write(&path, text.replacen(change.0, change.1, 1)).unwrap();
        bad.push(path);
    }
    bad.push(broken.join("missing.json"));
    bad.push(broken);
    let refused = Answer::Status("400 Bad Request", "{}");
    *testers.answers.lock().unwrap() = vec![Answer::Accept, refused];
    let mut paths: Vec<&Path> = bad.iter().map(PathBuf::as_path).collect();
    paths.insert(1, dep);
    paths.push(&ran.run_dir);
    let sent = mirror.submit(&config, &paths);
    assert_eq!(sent.code, Some(1), "{}", sent.show());
    for path in &bad {
        let line = format!("{}: ", path.display());
        assert!(sent.stderr.contains(&line), "{}", sent.show());
    }
    let line = format!("{}: submitted (id-1)\n", dep.display());
    assert!(sent.stdout.contains(&line), "{}", sent.show());
    // It is in the directory, too.
    let line = format!("{}: skipped, was submitted before (id-1)\n", dep.display());
    assert!(sent.stdout.contains(&line), "{}", sent.show());
    let line = format!("{}: not submitted: ", goal.display());
    assert!(sent.stderr.contains(&line), "{}", sent.show());
    assert_eq!(testers.grades(), ["Dep pass", "Goal pass"]);

    // Only the other one is left, and then none are.
    for _ in 0..2 {
        let sent = mirror.submit(&config, &[&ran.run_dir]);
        assert_eq!(sent.code, Some(0), "{}", sent.show());
        assert_eq!(testers.grades(), ["Dep pass", "Goal pass", "Goal pass"]);
    }
    // They are what they were, and not from here and now.
    for ((path, saved), text) in saved.iter().zip(&texts) {
        assert_eq!(&std::fs::read(path).unwrap(), text);
        let got = testers.got.lock().unwrap();
        let mut last = got
            .iter()
            .rfind(|r| grade(r) == grade(&saved["report"]))
            .unwrap()
            .clone();
        last.as_object_mut().unwrap().remove("reporter");
        assert_eq!(last, saved["report"]);
        assert_eq!(
            last["environment"]["system"]["variables"]["SMOKE_TESTING"],
            "then"
        );
    }

    let sent = mirror.submit("", &[&ran.run_dir]);
    assert_eq!(sent.code, Some(1), "{}", sent.show());
    assert!(
        sent.stderr.contains("`email` is not set"),
        "{}",
        sent.show()
    );
}

#[test]
fn a_release_is_only_reported_once_for_the_same_grade() {
    let Some(mirror) = TestMirror::new("report-once", &reported_dists()) else {
        return;
    };
    // It is tested for its own sake, and to be installed for the other.
    let testers = Testers::new();
    let args = ["test", "--report", "Acme::UPT::Dep", "Acme::UPT::Goal"];
    let ran = mirror.run_with("once", &testers.config(""), &args, &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    let tested = ran.stdout.matches("Acme-UPT-Dep-1.00  test  ok\n").count();
    assert_eq!(tested, 2, "{}", ran.show());
    assert_eq!(
        testers.grades(),
        ["Dep pass", "Goal pass"],
        "{}",
        ran.show()
    );
}

#[test]
fn what_an_overlay_added_is_not_reported() {
    let Some(mirror) = TestMirror::new("report-local", &reported_dists()) else {
        return;
    };
    // The prerequisite is the only one that is.
    let dir = mirror.tmp.path().join("mirror");
    let local = "L/LO/LOCAL/Acme-UPT-Dep-1.00.tar.gz";
    let goal = "A/AC/ACME/Acme-UPT-Goal-1.00.tar.gz";
    std::fs::create_dir_all(dir.join("authors/id/L/LO/LOCAL")).unwrap();
    std::fs::rename(
        dir.join("authors/id/A/AC/ACME/Acme-UPT-Dep-1.00.tar.gz"),
        dir.join("authors/id").join(local),
    )
    .unwrap();
    let mut index = PackageDetails::new();
    for (module, path) in [("Acme::UPT::Dep", local), ("Acme::UPT::Goal", goal)] {
        let version = Some("1.00".to_string());
        index
            .add_entry(Entry::new(module.to_string(), version, path.to_string()))
            .unwrap();
    }
    let index = index.to_gz_bytes().unwrap();
    std::fs::write(dir.join("modules/02packages.details.txt.gz"), index).unwrap();

    let testers = Testers::new();
    for option in ["--report", "--save-report"] {
        let args = ["install", option, "Acme::UPT::Goal"];
        let ran = mirror.run_with(&format!("l{option}"), &testers.config(""), &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(ran.steps("Dep").contains(&"test"), "{}", ran.show());
        assert_eq!(saved_grades(&ran), ["Goal pass"], "{}", ran.show());
        let message = "no report about Acme-UPT-Dep-1.00: it was added to the mirror as LOCAL";
        assert!(ran.stderr.contains(message), "{}", ran.show());
        // Nor is one that says so sent later.
        let (path, _) = saved_reports(&ran).pop().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let path = path.with_file_name("changed.json");
        std::fs::write(&path, text.replace("\"ACME\"", "\"LOCAL\"")).unwrap();
        let sent = mirror.submit(&testers.config(""), &[&path]);
        assert_eq!(sent.code, Some(1), "{}", sent.show());
    }
    assert_eq!(testers.grades(), ["Goal pass"]);
}

#[test]
fn only_one_process_at_a_time_submits_a_report() {
    let Some(mirror) = TestMirror::new("report-lock", &reported_dists()) else {
        return;
    };
    for (n, (first, sent)) in [(Answer::AcceptLate, 1), (Answer::HangUpLate, 2)]
        .into_iter()
        .enumerate()
    {
        let testers = Testers::new();
        *testers.answers.lock().unwrap() = vec![first];
        let config = testers.config("");
        let args = ["test", "--save-report", "Acme::UPT::Dep"];
        let ran = mirror.run_with(&format!("lock{n}"), &config, &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        let report = saved_reports(&ran).pop().unwrap().0;
        // By another name, and all in the directory: it is the same one.
        let paths = [report.as_path(), &ran.run_dir, &report, &ran.run_dir];
        let all: Vec<Ran> = std::thread::scope(|scope| {
            let (mirror, config) = (&mirror, &config);
            let all = paths.map(|path| scope.spawn(move || mirror.submit(config, &[path])));
            all.into_iter().map(|one| one.join().unwrap()).collect()
        });
        let show = || all.iter().map(Ran::show).collect::<String>();
        assert_eq!(testers.grades().len(), sent, "{}", show());
        let count = |text: &str| all.iter().filter(|ran| ran.stdout.contains(text)).count();
        assert_eq!(count(": submitted (id-"), 1, "{}", show());
        assert_eq!(
            count(": skipped, was submitted before"),
            4 - sent,
            "{}",
            show()
        );
        // The next one tries again after there was no answer, like it would later.
        let has = |text: &str| all.iter().filter(|ran| ran.stderr.contains(text)).count();
        assert_eq!(has("it may have arrived or not"), sent - 1, "{}", show());
        assert_eq!(has("may be there twice now"), sent - 1, "{}", show());
        assert!(has("waiting for another process") > 0, "{}", show());
    }
}

#[test]
fn only_tests_that_are_run_count_for_the_grade() {
    const ANOTHER: &str = "use ExtUtils::MakeMaker;\nWriteMakefile(NAME => 'Another');\n";
    let dist = |name, files| MockDist::new(name, "", ONLY_EUMM, &[]).with_files(files);
    let dists = [
        dist("Acme-UPT-Example", &[("examples/Makefile.PL", ANOTHER)]),
        // It is not even looked at that deep.
        dist("Acme-UPT-Deep", &[("examples/one/Makefile.PL", ANOTHER)]),
        dist(
            "Acme-UPT-Part",
            &[
                ("Part/Makefile.PL", ANOTHER),
                ("Part/t/ok.t", "print qq(1..1\\nok 1\\n);\n"),
            ],
        ),
        dist(
            "Acme-UPT-PartFails",
            &[
                ("Part/Makefile.PL", ANOTHER),
                ("Part/t/no.t", "print qq(1..1\\nnot ok 1\\n);\n"),
            ],
        ),
        dist(
            "Acme-UPT-PartScript",
            &[
                ("Part/Makefile.PL", ANOTHER),
                ("Part/test.pl", "print qq(fine\\n);\n"),
            ],
        ),
        dist("Acme-UPT-Script", &[("test.pl", "print qq(fine\\n);\n")]),
    ];
    let Some(mirror) = TestMirror::new("report-nested", &dists) else {
        return;
    };
    for (leaf, grade) in [
        ("Example", "unknown"),
        ("Deep", "unknown"),
        ("Part", "pass"),
        ("PartFails", "fail"),
        ("PartScript", "pass"),
        ("Script", "pass"),
    ] {
        let spec = format!("Acme::UPT::{leaf}");
        let ran = mirror.run(leaf, &["test", "--save-report", &spec], &[]);
        assert_eq!(
            saved_grades(&ran),
            [format!("{leaf} {grade}")],
            "{}",
            ran.show()
        );
        assert_eq!(ran.code, Some(i32::from(grade == "fail")), "{}", ran.show());
    }
}

/// Serve these on an HTTP server, by their path and query. `/moved` leads to the first.
fn serve_files(files: Vec<(&'static str, Vec<u8>)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut first, mut line) = (String::new(), String::new());
            reader.read_line(&mut first).unwrap();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let path = first.split(' ').nth(1).unwrap_or_default();
            let found = files.iter().find(|(name, _)| *name == path);
            match found {
                Some((_, bytes)) => respond(&mut stream, "200 OK", "x/y", bytes),
                None if path == "/moved" => {
                    let status = format!("302 Found\r\nLocation: {}", files[0].0);
                    respond(&mut stream, &status, "x/y", b"");
                }
                None => respond(&mut stream, "404 Not Found", "x/y", b""),
            }
        }
    });
    format!("127.0.0.1:{port}")
}

/// An FTP server that refuses the login, at the password or already at the user name, and
/// tells what it got. With `is_malformed`, that is no valid reply.
fn start_refusing_ftp_server(at: &'static str, is_malformed: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = stream.write_all(b"220 hello\r\n");
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let code = match (line.starts_with(at), is_malformed) {
                    (false, _) => "331",
                    (true, false) => "530",
                    (true, true) => "what",
                };
                let _ = stream.write_all(format!("{code} {line}").as_bytes());
                line.clear();
            }
        }
    });
    port
}

/// The archive of a changed `Acme-UPT-Top`, of the same version as the one in the mirror.
fn changed_top(tmp: &Path) -> Vec<u8> {
    let parent = tmp.join("changed");
    let top = &mock_dists()[0];
    top.write_tree(&parent);
    let source = "package Acme::UPT::Top;\nour $VERSION = '1.00';\n# changed\n1;\n";
    let path = parent.join(top.dir_name()).join("lib/Acme/UPT/Top.pm");
    std::fs::write(path, source).unwrap();
    top.tarball(&parent)
}

#[test]
fn archives_go_through_the_steps_of_each_command() {
    let Some(mirror) = TestMirror::new("archive", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    let bytes = changed_top(tmp);
    std::fs::create_dir_all(tmp.join("my files")).unwrap();
    let file = tmp.join("my files/what is this");
    std::fs::write(&file, &bytes).unwrap();
    let host = serve_files(vec![
        ("/get/a%20b?sig=hush", bytes.clone()),
        // This is what the directory next to it is called.
        ("/unpacking", bytes.clone()),
    ]);
    let ftp = HashMap::from([("/a b".to_string(), bytes.clone())]);
    let specs = [
        "./my files/what is this".to_string(),
        file.to_str().unwrap().to_string(),
        format!("file://{}", file.to_str().unwrap().replace(' ', "%20")),
        format!("http://me:hush@{host}/get/a%20b?sig=hush"),
        format!("http://{host}/moved"),
        format!("http://{host}/unpacking"),
        format!("ftp://127.0.0.1:{}/a%20b", start_ftp_server(ftp)),
    ];
    std::thread::scope(|scope| {
        for (n, spec) in specs.iter().enumerate() {
            let (mirror, bytes, file) = (&mirror, &bytes, &file);
            scope.spawn(move || {
                let is_local = n < 3;
                for (command, flags, steps) in [
                    ("install", &[][..], &["build", "test", "install"][..]),
                    ("install", &["-n"], &["build", "install"]),
                    ("test", &["-n"], &["build", "test"]),
                    ("installdeps", &["-n"], &[]),
                ] {
                    let tag = format!("{n}-{command}{}", flags.len());
                    let args = [&[command, spec], flags].concat();
                    let ran = mirror.run(&tag, &args, &[]);
                    let case = format!("{args:?}: {}", ran.show());
                    assert_eq!(ran.code, Some(0), "{case}");
                    let mut expected = vec!["pre-configure"];
                    if !is_local {
                        expected.insert(0, "fetch");
                    }
                    if command != "installdeps" {
                        expected.push("configure");
                    }
                    expected.extend(steps);
                    assert_eq!(ran.steps("Top"), expected, "{case}");
                    assert_eq!(ran.installed("Top"), command == "install", "{case}");
                    assert!(ran.installed("Runtime"), "{case}");
                    // Its own tests are run by `test`, whatever it says about others.
                    let needs_test = flags.is_empty() || command == "test";
                    assert_eq!(ran.installed("Test"), needs_test, "{case}");
                    let warns = ran.stderr.contains("no SHA-256 for http")
                        || ran.stderr.contains("no SHA-256 for ftp");
                    assert_eq!(warns, !is_local, "{case}");
                    let log = std::fs::read_to_string(ran.run_dir.join("install.log")).unwrap();
                    assert!(!case.replace(spec, "").contains("hush"), "{case}");
                    assert!(!log.contains("hush"), "{log}");
                    assert_eq!(ran.run_dir.join("archives").exists(), !is_local, "{case}");
                }
                // The original is as it was.
                assert_eq!(&std::fs::read(file).unwrap(), bytes);
            });
        }
    });
    assert_eq!(names_in(&tmp.join("my files")), ["what is this"]);
}

#[test]
fn archives_are_not_taken_for_the_release_of_the_same_version() {
    let Some(mirror) = TestMirror::new("archive-same", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    std::fs::write(tmp.join("top.tgz"), changed_top(tmp)).unwrap();
    let is_changed = |ran: &Ran| {
        let path = ran.install_base.join("lib/perl5/Acme/UPT/Top.pm");
        std::fs::read_to_string(path).unwrap().contains("# changed")
    };
    let testers = Testers::new();
    let config = testers.config("");
    let release = ["install", "--dist", "Acme-UPT-Top"];
    let archive = ["install", "--report", "./top.tgz"];

    assert!(!is_changed(&mirror.run("same", &release, &[])));
    for _ in 0..2 {
        let ran = mirror.run_with("same", &config, &archive, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
        assert!(ran.steps("Top").contains(&"install"), "{}", ran.show());
        assert!(is_changed(&ran), "{}", ran.show());
        assert!(saved_reports(&ran).is_empty(), "{}", ran.show());
    }
    // It is not known to be the release.
    let ran = mirror.run("same", &release, &[]);
    assert!(!is_changed(&ran), "{}", ran.show());
    assert!(testers.grades().is_empty());

    // All kinds in one run, in their order, and the same one only once.
    let dir = local_dist(&tmp.join("local"), &here_dist());
    let args = [
        "install",
        "Acme::UPT::Top",
        "./top.tgz",
        dir.to_str().unwrap(),
        "./top.tgz",
        "Acme::UPT::Build",
    ];
    let ran = mirror.run("mixed", &args, &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(is_changed(&ran), "{}", ran.show());
    let steps = ran.steps("Top");
    assert_eq!(steps.iter().filter(|step| **step == "install").count(), 2);
    assert!(ran.installed("Here") && ran.installed("Build"));
}

#[test]
fn archives_without_metadata() {
    let bare = MockDist::new("Acme-UPT-Bare", "", ONLY_EUMM, PASSING).without_meta();
    let Some(mirror) = TestMirror::new("archive-bare", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    let parent = tmp.join("bare");
    let dir = local_dist(&parent, &bare);
    // Nothing is called like it.
    std::fs::rename(&dir, parent.join("main")).unwrap();
    let out = Command::new("tar")
        .args(["-cf", "../x", "main"])
        .current_dir(&parent)
        .status();
    assert!(out.unwrap().success());
    let ran = mirror.run("bare", &["install", "./x"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    assert!(ran.stdout.contains("main  install  ok"), "{}", ran.show());
    assert!(ran.installed("Bare"), "{}", ran.show());
    let records = find_dir(&ran.install_base, ".meta").unwrap();
    assert!(records.join("Acme-UPT-Bare-1.00").is_dir());
}

#[test]
fn archives_that_are_none() {
    let Some(mirror) = TestMirror::new("archive-bad", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    std::fs::write(tmp.join("text"), "text").unwrap();
    std::fs::write(tmp.join("broken.tar.gz"), "text").unwrap();
    std::fs::write(tmp.join("Top.tar.gz"), changed_top(tmp)).unwrap();
    let flat = Command::new("tar")
        .args(["-cf", "flat.tar", "text"])
        .current_dir(tmp)
        .status();
    assert!(flat.unwrap().success());
    let host = serve_files(vec![("/text", b"text".to_vec())]);
    let missing = format!("http://me:hush@{host}/none?sig=hush");
    let text = format!("http://{host}/text");
    let ftp = |at, is_malformed| {
        let port = start_refusing_ftp_server(at, is_malformed);
        format!("ftp://hush:hush%40x@127.0.0.1:{port}/x.tar.gz")
    };
    let (ftp_user, ftp_pass) = (ftp("USER", false), ftp("PASS", false));
    let ftp_malformed = ftp("PASS", true);
    for (spec, why) in [
        ("./none.tar.gz", "none.tar.gz"),
        ("./text", "neither a directory nor an archive"),
        ("./broken.tar.gz", "unpacking"),
        ("./flat.tar", "does not have a directory in it"),
        ("file:///no/such.tar.gz?token=hush", "/no/such.tar.gz"),
        ("file://me:hush@elsewhere/x.tar.gz", "file"),
        ("https:/me:hush@h/x.tar.gz", "not a valid URL"),
        ("https://me:hush@h:x/x.tar.gz", "not a valid URL"),
        (&ftp_user, "FTP `USER ***` was rejected: 530"),
        (&ftp_pass, "FTP `PASS ***` was rejected: 530"),
        (&ftp_malformed, "no valid FTP reply to `PASS ***`"),
        ("ftp://hush%0D%0ADELE%20x@127.0.0.1:1/x", "has a line break"),
        ("rsync://h/x.tar.gz", "only http, https, ftp and file"),
        ("ftp://127.0.0.1:1/x.tar.gz", "ftp://127.0.0.1:1"),
        (&missing, "HTTP 404"),
        (&text, "unpacking"),
        // It is a name, but there is a file.
        ("Top.tar.gz", "for the file, use `./Top.tar.gz`"),
    ] {
        for command in ["install", "test", "installdeps"] {
            let ran = mirror.run("bad", &[command, spec], &[]);
            assert_eq!(ran.code, Some(1), "{}", ran.show());
            assert!(ran.stderr.contains(why), "{why}: {}", ran.show());
            assert!(!ran.show().contains("hush"), "{}", ran.show());
        }
        let (code, stdout, stderr) =
            run_fetch(fetch_cmd(tmp, &mirror.base, &["download", spec]), "");
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
        assert!(stderr.contains(why), "{why}: {stderr}");
        assert!(!stderr.contains("hush"), "{stderr}");
    }
}

#[test]
fn download_and_look_take_archives() {
    let Some(mirror) = TestMirror::new("archive-fetch", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    let bytes = changed_top(tmp);
    std::fs::write(tmp.join("top"), &bytes).unwrap();
    let host = serve_files(vec![("/install.log?sig=hush", bytes)]);
    let url = format!("http://{host}/install.log?sig=hush");
    for (spec, more) in [("./top", &[][..]), (&url, &["archives"])] {
        // There is no mirror, and no need for one.
        let cmd = fetch_cmd(tmp, "file:///none", &["download", "-v", spec]);
        let (code, stdout, stderr) = run_fetch(cmd, "");
        assert_eq!(code, Some(0), "{stderr}");
        assert!(!stderr.contains("hush"), "{stderr}");
        let dir = PathBuf::from(stdout.strip_suffix('\n').unwrap());
        let source = std::fs::read_to_string(dir.join("lib/Acme/UPT/Top.pm")).unwrap();
        assert!(source.contains("# changed"));
        assert!(!dir.join("Makefile").exists());
        let expected = [&["Acme-UPT-Top-1.00"], more].concat();
        assert_eq!(names_in(dir.parent().unwrap()), expected);

        #[cfg(unix)]
        {
            let mut cmd = fetch_cmd(tmp, "file:///none", &["look", spec]);
            cmd.env("SHELL", "/bin/sh");
            let (code, stdout, stderr) = run_fetch(cmd, "echo \"in $PWD\"; exit 3\n");
            assert_eq!(code, Some(3), "{stderr}");
            assert!(
                stdout.contains("/Acme-UPT-Top-1.00\n"),
                "{stdout}\n{stderr}"
            );
        }
    }
}

#[test]
fn archives_with_invalid_metadata_can_be_looked_at() {
    let Some(mirror) = TestMirror::new("archive-meta", &mock_dists()) else {
        return;
    };
    let tmp = mirror.tmp.path();
    for (file, without) in [("META.json", None), ("META.yml", Some("META.json"))] {
        let parent = tmp.join(file);
        let dist = &mock_dists()[4];
        let dir = local_dist(&parent, dist);
        if let Some(without) = without {
            std::fs::remove_file(dir.join(without)).unwrap();
        }
        std::fs::write(dir.join(file), "{ not: [valid").unwrap();
        let archive = tmp.join(format!("{file}.tgz"));
        std::fs::write(&archive, dist.tarball(&parent)).unwrap();
        let spec = archive.to_str().unwrap();

        let (code, stdout, stderr) =
            run_fetch(fetch_cmd(tmp, "file:///none", &["download", spec]), "");
        assert_eq!(code, Some(0), "{stderr}");
        assert!(stdout.ends_with("/Acme-UPT-Runtime-1.00\n"), "{stdout}");
        assert!(stderr.contains("warning: the metadata in"), "{stderr}");
        assert!(stderr.contains(file), "{stderr}");
        #[cfg(unix)]
        {
            let mut cmd = fetch_cmd(tmp, "file:///none", &["look", spec]);
            cmd.env("SHELL", "/bin/sh");
            let (code, stdout, stderr) = run_fetch(
                cmd,
                &format!("read -r line < {file}\necho \"$line\"\nexit 3\n"),
            );
            assert_eq!(code, Some(3), "{stderr}");
            assert!(stdout.contains("{ not: [valid"), "{stdout}");
        }
        for command in ["install", "test", "installdeps"] {
            let ran = mirror.run("meta", &[command, spec], &[]);
            assert_eq!(ran.code, Some(1), "{}", ran.show());
            assert!(ran.stderr.contains(file), "{}", ran.show());
            assert!(ran.steps("Runtime").is_empty(), "{}", ran.show());
        }
    }
}

/// A release for [`releases_mirror`].
struct Rel {
    /// `<dist>-<version>`, without `Acme-UPT-`, and maybe with `<author>/` before that.
    name: &'static str,
    /// `Acme::UPT::<leaf>` and its version, and whether the index has that in this release.
    modules: &'static [(&'static str, &'static str, bool)],
    prereqs: &'static str,
    test: &'static str,
}

/// A mirror with several releases of a distribution.
fn releases_mirror(tag: &str, releases: &[Rel]) -> Option<TestMirror> {
    let mirror = TestMirror::new(tag, &[])?;
    let src = mirror.tmp.path().join("src");
    let mut index = PackageDetails::new();
    for release in releases {
        let (author, name) = release
            .name
            .split_once('/')
            .unwrap_or(("ACME", release.name));
        let name = format!("Acme-UPT-{name}");
        let (dist, version) = name.rsplit_once('-').unwrap();
        let src = src.join(author);
        let root = src.join(&name);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // Those of `Arch` that are older go where perl looks first.
        let more = match release.name {
            "Arch-1.00" => {
                ", PM => { map { ($_ => '$(INST_ARCHLIB)/' . substr $_, 4) } \
                 <lib/Acme/UPT/*.pm> }"
            }
            _ => "",
        };
        let makefile = format!(
            "use ExtUtils::MakeMaker;\n\
             WriteMakefile(NAME => '{}', VERSION => '{version}'{more});\n",
            dist.replace('-', "::")
        );
        write("Makefile.PL", &makefile);
        let meta = format!(
            r#"{{"name":"{dist}","version":"{version}","dynamic_config":0,
                "release_status":"stable","meta-spec":{{"version":2}},"prereqs":{}}}"#,
            release.prereqs
        );
        write("META.json", &meta);
        write(
            "t/it.t",
            &format!("print qq(1..1\\n);\n{}\nprint qq(ok 1\\n);\n", release.test),
        );
        let (a, ab) = (&author[..1], &author[..2]);
        let rel = format!("{a}/{ab}/{author}/{name}.tar.gz");
        for (leaf, version, is_indexed) in release.modules {
            let text = format!("package Acme::UPT::{leaf};\nour $VERSION = '{version}';\n1;\n");
            write(&format!("lib/Acme/UPT/{leaf}.pm"), &text);
            if *is_indexed {
                let module = format!("Acme::UPT::{leaf}");
                let entry = Entry::new(module, Some(version.to_string()), rel.clone());
                index.add_entry(entry).unwrap();
            }
        }
        let archive = mirror.tmp.path().join("mirror/authors/id").join(&rel);
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(&name)
            .status();
        assert!(status.unwrap().success());
    }
    let index = index.to_gz_bytes().unwrap();
    let path = "mirror/modules/02packages.details.txt.gz";
    std::fs::write(mirror.tmp.path().join(path), index).unwrap();
    Some(mirror)
}

/// `Cat` is only in the older one.
const ANIMALS: [Rel; 2] = [
    Rel {
        name: "Animals-1.00",
        modules: &[
            ("Ant", "1.00", false),
            ("Cat", "1.00", true),
            ("Dog", "1.00", false),
        ],
        prereqs: "{}",
        test: "",
    },
    Rel {
        name: "Animals-2.00",
        modules: &[
            ("Ant", "2.00", true),
            ("Animals", "2.00", true),
            ("Dog", "2.00", true),
        ],
        prereqs: "{}",
        test: "",
    },
];

impl Ran {
    /// How often `Acme-UPT-<release>` was installed.
    fn installs(&self, release: &str) -> usize {
        let line = format!("Acme-UPT-{release}  install  ok\n");
        self.stdout.matches(&line).count()
    }

    /// Assert that these modules are installed in these versions.
    fn has(&self, modules: &[(&str, &str)]) {
        assert_eq!(self.code, Some(0), "{}", self.show());
        for (leaf, version) in modules {
            let path = format!("lib/perl5/Acme/UPT/{leaf}.pm");
            let text = std::fs::read_to_string(self.install_base.join(path));
            let text = text.unwrap_or_default();
            assert!(
                text.contains(&format!("'{version}'")),
                "{leaf}: {}",
                self.show()
            );
        }
    }
}

#[test]
fn releases_of_the_same_distribution_are_told_apart() {
    let Some(mirror) = releases_mirror("releases", &ANIMALS) else {
        return;
    };
    let both = &[("Cat", "1.00"), ("Dog", "2.00"), ("Ant", "2.00")][..];
    let (cat, dog, ant) = ("Acme::UPT::Cat", "Acme::UPT::Dog", "Acme::UPT::Ant");
    let dist = "Acme-UPT-Animals";
    // How often each is installed.
    for (n, (specs, old, new)) in [
        (&[cat, dog][..], 1, 1),
        // The older one replaces what is newer, which then has to be installed again.
        (&[dog, cat], 1, 2),
        (&[cat, dist], 1, 1),
        (&[dist, cat], 1, 2),
        (&[dog, cat, dog, dist, ant, cat], 1, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let tag = format!("animals-{n}");
        let args = [&["install"], specs].concat();
        let ran = mirror.run(&tag, &args, &[]);
        ran.has(both);
        assert_eq!(ran.installs("Animals-1.00"), old, "{}", ran.show());
        assert_eq!(ran.installs("Animals-2.00"), new, "{}", ran.show());
        // Its tests passed the first time.
        let tests = ran
            .stdout
            .matches("Acme-UPT-Animals-2.00  test  ok\n")
            .count();
        assert_eq!(tests, 1, "{}", ran.show());

        // All of it is current.
        let ran = mirror.run(&tag, &args, &[]);
        ran.has(both);
        assert!(!ran.stdout.contains("fetch"), "{}", ran.show());
        // Unless there is this.
        let ran = mirror.run(&tag, &[&args[..], &["--reinstall"]].concat(), &[]);
        ran.has(both);
        assert_eq!(ran.installs("Animals-1.00"), old, "{}", ran.show());
        assert_eq!(ran.installs("Animals-2.00"), new, "{}", ran.show());
    }

    // The same release is only installed once, whatever it is asked for by.
    let ran = mirror.run("same", &["install", dog, ant, dist, dog], &[]);
    ran.has(&[("Dog", "2.00")]);
    assert_eq!(ran.installs("Animals-2.00"), 1, "{}", ran.show());

    // What was there before, and was skipped, counts too.
    for spec in [dog, dist] {
        let tag = format!("before-{spec}").replace(':', "");
        mirror
            .run(&tag, &["install", spec], &[])
            .has(&[("Dog", "2.00")]);
        let ran = mirror.run(&tag, &["install", spec, cat], &[]);
        assert!(ran.stdout.contains("skipped"), "{}", ran.show());
        ran.has(&[("Dog", "2.00"), ("Cat", "1.00")]);
    }
    // Testing one of them does not keep the other from being tested.
    let ran = mirror.run("test", &["test", cat, dog], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
    for release in ["1.00", "2.00"] {
        let line = format!("Acme-UPT-Animals-{release}  test  ok\n");
        assert!(ran.stdout.contains(&line), "{}", ran.show());
    }
}

#[test]
fn prerequisites_can_be_in_several_releases_of_a_distribution() {
    const NEEDS: &str =
        r#"{"runtime":{"requires":{"Acme::UPT::Ant":"2.00","Acme::UPT::Cat":"0"}}}"#;
    const CHECK: &str = "require Acme::UPT::Cat; require Acme::UPT::Ant;\n\
        Acme::UPT::Ant->VERSION(2);";
    let one = |name, modules, prereqs, test| Rel {
        name,
        modules,
        prereqs,
        test,
    };
    let mut releases = Vec::from(ANIMALS);
    releases.extend([
        // `Ant` is installed first.
        one("Zoo-1.00", &[("Zoo", "1.00", true)], NEEDS, CHECK),
        one(
            "Early-1.00",
            &[("Early", "1.00", true)],
            r#"{"configure":{"requires":{"Acme::UPT::Ant":"2.00","Acme::UPT::Cat":"0"}}}"#,
            CHECK,
        ),
        one(
            "NeedsAnt-1.00",
            &[("NeedsAnt", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Ant":"2.00"}}}"#,
            "",
        ),
        one(
            "NeedsCat-1.00",
            &[("NeedsCat", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Cat":"0"}}}"#,
            "",
        ),
    ]);
    let Some(mirror) = releases_mirror("releases-prereqs", &releases) else {
        return;
    };
    let both = &[("Cat", "1.00"), ("Ant", "2.00")][..];
    for (tag, args) in [
        ("zoo", &["install", "Acme::UPT::Zoo"][..]),
        ("early", &["install", "Acme::UPT::Early"]),
        ("test", &["test", "Acme::UPT::Zoo"]),
        ("deps", &["installdeps", "Acme::UPT::Zoo"]),
        // The second one replaces what the first one needs.
        (
            "two",
            &["install", "Acme::UPT::NeedsAnt", "Acme::UPT::NeedsCat"],
        ),
        (
            "two-deps",
            &["installdeps", "Acme::UPT::NeedsAnt", "Acme::UPT::NeedsCat"],
        ),
        (
            "spec",
            &["install", "Acme::UPT::NeedsAnt", "Acme::UPT::Cat"],
        ),
        ("ephemeral", &["install", EPHEMERAL, "Acme::UPT::Zoo"]),
    ] {
        let ran = mirror.run(tag, args, &[]);
        ran.has(both);
        assert_eq!(ran.installs("Animals-1.00"), 1, "{}", ran.show());
        assert_eq!(ran.installs("Animals-2.00"), 2, "{}", ran.show());
    }
}

#[test]
fn what_a_cpanfile_needs_is_restored() {
    let mut releases = Vec::from(ANIMALS);
    releases.push(Rel {
        name: "NeedsCat-1.00",
        modules: &[("NeedsCat", "1.00", true)],
        prereqs: r#"{"runtime":{"requires":{"Acme::UPT::Cat":"0"}}}"#,
        test: "",
    });
    let Some(mirror) = releases_mirror("releases-cpanfile", &releases) else {
        return;
    };
    let dir = cpanfile_project(&mirror, "app", "requires 'Acme::UPT::Ant', '2.00';\n");
    for specs in [
        ["./cpanfile", "Acme::UPT::NeedsCat"],
        [".", "Acme::UPT::NeedsCat"],
    ] {
        let tag = format!("cpanfile-{}", specs[0].len());
        let args = [&["installdeps"][..], &specs].concat();
        let ran = mirror.run_in(&dir, &tag, &args, &[]);
        ran.has(&[("Cat", "1.00"), ("Ant", "2.00")]);
        assert_eq!(ran.installs("Animals-2.00"), 2, "{}", ran.show());
    }
}

#[test]
fn releases_with_the_same_name_are_told_apart() {
    let one = |name, modules, prereqs| Rel {
        name,
        modules,
        prereqs,
        test: "",
    };
    let releases = [
        one("ACME/Same-1.00", &[("Pick", "2.00", true)], "{}"),
        one(
            "BOB/Same-1.00",
            &[("Other", "1.00", true), ("Pick", "1.00", false)],
            "{}",
        ),
        one(
            "NeedsPick-1.00",
            &[("NeedsPick", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Pick":"2.00"}}}"#,
        ),
        one(
            "NeedsOther-1.00",
            &[("NeedsOther", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Other":"0"}}}"#,
        ),
    ];
    let Some(mirror) = releases_mirror("releases-same", &releases) else {
        return;
    };
    for (n, specs) in [["NeedsPick", "NeedsOther"], ["Pick", "Other"]]
        .into_iter()
        .enumerate()
    {
        let specs = specs.map(|leaf| format!("Acme::UPT::{leaf}"));
        let ran = mirror.run(
            &format!("same-{n}"),
            &["install", &specs[0], &specs[1]],
            &[],
        );
        ran.has(&[("Pick", "2.00"), ("Other", "1.00")]);
        assert_eq!(ran.installs("Same-1.00"), 3, "{}", ran.show());
    }
}

/// The older one is where perl looks first, so installing the newer one again does not help.
#[test]
fn what_perl_finds_counts_and_not_what_was_installed_last() {
    let one = |name, modules, prereqs| Rel {
        name,
        modules,
        prereqs,
        test: "",
    };
    let releases = [
        one(
            "Arch-1.00",
            &[("Cat", "1.00", true), ("Dog", "1.00", false)],
            "{}",
        ),
        one("Arch-2.00", &[("Dog", "2.00", true)], "{}"),
        one(
            "NeedsDog-1.00",
            &[("NeedsDog", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Dog":"2.00"}}}"#,
        ),
        one(
            "NeedsCat-1.00",
            &[("NeedsCat", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Cat":"0"}}}"#,
        ),
        // There is no such version.
        one(
            "NeedsMore-1.00",
            &[("NeedsMore", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Dog":"3.00"}}}"#,
        ),
    ];
    let Some(mirror) = releases_mirror("releases-arch", &releases) else {
        return;
    };
    // What is there before, and then what is installed.
    for (n, (before, command, specs)) in [
        (None, "install", ["Cat", "Dog"]),
        (None, "install", ["Dog", "Cat"]),
        (None, "install", ["NeedsDog", "Cat"]),
        // This is never satisfied, not even by the time that it is installed.
        (None, "install", ["Cat", "NeedsDog"]),
        (None, "installdeps", ["NeedsCat", "NeedsDog"]),
        (Some("Dog"), "install", ["Cat", "NeedsDog"]),
    ]
    .into_iter()
    .enumerate()
    {
        let tag = format!("arch-{n}");
        let spec = |leaf: &str| format!("Acme::UPT::{leaf}");
        if let Some(before) = before {
            let ran = mirror.run(&tag, &["install", &spec(before)], &[]);
            assert_eq!(ran.code, Some(0), "{}", ran.show());
        }
        let ran = mirror.run(&tag, &[command, &spec(specs[0]), &spec(specs[1])], &[]);
        assert_eq!(ran.code, Some(1), "{specs:?}: {}", ran.show());
        let message = "not all of this can be installed together: ";
        assert!(ran.stderr.contains(message), "{}", ran.show());
        assert!(
            ran.stderr.contains("is not found, but 1.00 in "),
            "{}",
            ran.show()
        );
        if specs[1] == "NeedsDog" {
            let message = "Acme-UPT-NeedsDog-1.00 needs Acme::UPT::Dog (2.00), which is not found";
            assert!(ran.stderr.contains(message), "{}", ran.show());
        }
    }
    // Nothing that this run does is in the way of a version that there is not.
    for specs in [&["NeedsMore"][..], &["Cat", "NeedsMore"]] {
        let modules: Vec<String> = specs.iter().map(|s| format!("Acme::UPT::{s}")).collect();
        let mut args = vec!["install"];
        args.extend(modules.iter().map(String::as_str));
        let ran = mirror.run(&specs.join("-"), &args, &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
    }
    // Alone, each is fine.
    for leaf in ["Cat", "Dog", "NeedsDog"] {
        let ran = mirror.run(leaf, &["install", &format!("Acme::UPT::{leaf}")], &[]);
        assert_eq!(ran.code, Some(0), "{}", ran.show());
    }
}

/// Neither is installed for ever, even if they need each other.
#[test]
fn releases_can_need_other_releases_of_the_same_distribution() {
    let one = |name, modules, prereqs| Rel {
        name,
        modules,
        prereqs,
        test: "",
    };
    let releases = [
        one(
            "Ring-1.00",
            &[("Old", "1.00", true), ("Both", "1.00", false)],
            r#"{"runtime":{"requires":{"Acme::UPT::New":"0"}}}"#,
        ),
        one(
            "Ring-2.00",
            &[("New", "2.00", true), ("Both", "2.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Old":"0"}}}"#,
        ),
    ];
    let Some(mirror) = releases_mirror("releases-ring", &releases) else {
        return;
    };
    for specs in [
        &["Old"][..],
        &["New"],
        &["Both"],
        &["Old", "Both"],
        &["Both", "Old"],
    ] {
        let modules: Vec<String> = specs.iter().map(|s| format!("Acme::UPT::{s}")).collect();
        let mut args = vec!["install"];
        args.extend(modules.iter().map(String::as_str));
        let ran = mirror.run(&specs.join("-"), &args, &[]);
        ran.has(&[("Old", "1.00"), ("New", "2.00")]);
        if specs.contains(&"Both") {
            ran.has(&[("Both", "2.00")]);
        }
    }
    // The one that is tested is not installed, but the other one is.
    let ran = mirror.run("test", &["test", "Acme::UPT::New"], &[]);
    ran.has(&[("Old", "1.00")]);
    assert!(!ran.installed("New"), "{}", ran.show());
    assert!(
        ran.stderr.contains("Acme-UPT-Ring-2.00 is being tested"),
        "{}",
        ran.show()
    );
}

#[test]
fn releases_that_replace_each_other_are_an_error() {
    let one = |name, modules, prereqs| Rel {
        name,
        modules,
        prereqs,
        test: "",
    };
    let releases = [
        one(
            "Mix-1.00",
            &[("Left", "2.00", true), ("Right", "1.00", false)],
            "{}",
        ),
        one(
            "Mix-2.00",
            &[("Left", "1.00", false), ("Right", "2.00", true)],
            "{}",
        ),
        one(
            "Needs-1.00",
            &[("Needs", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Left":"2.00","Acme::UPT::Right":"2.00"}}}"#,
        ),
        // Any version will do for this one.
        one(
            "Any-1.00",
            &[("Any", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Left":"0","Acme::UPT::Right":"0"}}}"#,
        ),
    ];
    let Some(mirror) = releases_mirror("releases-mix", &releases) else {
        return;
    };
    let ran = mirror.run(
        "specs",
        &["install", "Acme::UPT::Left", "Acme::UPT::Right"],
        &[],
    );
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    let message = "not all of this can be installed together: Acme::UPT::";
    assert!(ran.stderr.contains(message), "{}", ran.show());
    assert!(
        ran.stderr
            .contains("was replaced with 1.00 from Acme-UPT-Mix-")
    );

    let ran = mirror.run("needs", &["install", "Acme::UPT::Needs"], &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    let message = "what Acme-UPT-Needs-1.00 needs cannot all be installed";
    assert!(ran.stderr.contains(message), "{}", ran.show());
    assert!(!ran.installed("Needs"), "{}", ran.show());

    let ran = mirror.run("any", &["install", "Acme::UPT::Any"], &[]);
    assert_eq!(ran.code, Some(0), "{}", ran.show());
}

#[test]
fn an_optional_prerequisite_that_failed_is_not_taken_for_installed() {
    let one = |name, modules, prereqs, test| Rel {
        name,
        modules,
        prereqs,
        test,
    };
    let releases = [
        one(
            "Bad-1.00",
            &[("Bad", "1.00", true)],
            "{}",
            "die 'on purpose';",
        ),
        one(
            "Tries-1.00",
            &[("Tries", "1.00", true)],
            r#"{"runtime":{"recommends":{"Acme::UPT::Bad":"0"}}}"#,
            "",
        ),
        one(
            "Needs-1.00",
            &[("Needs", "1.00", true)],
            r#"{"runtime":{"requires":{"Acme::UPT::Bad":"0"}}}"#,
            "",
        ),
    ];
    let Some(mirror) = releases_mirror("releases-failed", &releases) else {
        return;
    };
    let args = ["install", "--try-recommended", "Acme::UPT::Tries"];
    let ran = mirror.run("tries", &args, &[]);
    ran.has(&[("Tries", "1.00")]);
    let ran = mirror.run("needs", &[&args[..], &["Acme::UPT::Needs"]].concat(), &[]);
    assert_eq!(ran.code, Some(1), "{}", ran.show());
    assert!(
        ran.stderr.contains("failed before in this run: "),
        "{}",
        ran.show()
    );
    assert!(!ran.installed("Needs"), "{}", ran.show());
    // It is not tried again.
    assert_eq!(ran.stdout.matches("Acme-UPT-Bad-1.00  fetch").count(), 1);
}
