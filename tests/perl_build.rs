//! Integration tests for `upt perl build`.
//!
//! What is built is not perl, but something with a `Configure` that takes the same options,
//! and installs a script that says that it is a certain version. So this takes `sh`, `make`
//! and `tar`, and is skipped without them. Nothing here gets to the network.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A self-deleting scratch directory under the system temp dir.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const CONFIGURE: &str = r#"#!/bin/sh
# Like the real one, for a development release.
if [ -n "$(sed -n 's/^#define PERL_VERSION [0-9]*[13579]$/x/p' patchlevel.h)" ]; then
    case " $* " in *' -Dusedevel '*) ;; *) echo 'Okay, bye.'; exit 1;; esac
fi
for arg; do
    echo "$arg" >> "$UPT_IT/args"
    case "$arg" in
        -Dprefix=*) prefix=${arg#-Dprefix=} ;;
        -Dusedevel) suffix=$(cat version) ;;
    esac
done
[ "$UPT_IT_FAIL" = Configure ] && exit 1
cat > Makefile <<END
all:
	@n=0; while [ -e "$UPT_IT/wait" ]; do echo x > "$UPT_IT/waiting"; sleep 0.05; \
	    n=\$\$((n + 1)); [ \$\$n -lt 400 ] || exit 1; done
	@echo "jobs \$(MAKEFLAGS)" >> "$UPT_IT/steps"
	@test "\$\$UPT_IT_FAIL" != make
test_harness:
	@echo test >> "$UPT_IT/steps"
	@test "\$\$UPT_IT_FAIL" != test
install:
	@echo install >> "$UPT_IT/steps"
	mkdir -p \$(DESTDIR)$prefix/bin
	@test "\$\$UPT_IT_FAIL" != install
	cp perl.sh \$(DESTDIR)$prefix/bin/perl$suffix
	chmod +x \$(DESTDIR)$prefix/bin/perl$suffix
END
"#;

struct Fixture {
    tmp: TempDir,
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn show(&self) -> String {
        format!("{:?}\n{}\n{}", self.code, self.stdout, self.stderr)
    }

    fn ok(&self) {
        assert_eq!(self.code, Some(0), "{}", self.show());
    }

    fn failed(&self, what: &str) {
        assert_eq!(self.code, Some(1), "{}", self.show());
        assert!(self.stderr.contains(what), "{what}: {}", self.show());
    }
}

const CONFIG: &str = "# Mine.\n[perlbuild]\npatch-perl = \"off\" # not a real one\n\n\
    [perl]\ndefault = \"sys\"\n\n[perl.sys]\nperl = \"/usr/bin/perl\"\n";

impl Fixture {
    /// `None`, with a message, when the tools it takes are not there.
    fn new(tag: &str) -> Option<Self> {
        for tool in ["make", "tar"] {
            let out = Command::new(tool).arg("--version").output();
            if !out.is_ok_and(|out| out.status.success()) {
                eprintln!("skipping perl build {tag} test: `{tool}` not on PATH");
                return None;
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("upt-perl-build-it-{tag}-{}-{nanos}", std::process::id());
        let tmp = std::env::temp_dir().join(name);
        for dir in ["home", "tmp", "bin"] {
            std::fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        std::fs::write(tmp.join("config.toml"), CONFIG).unwrap();
        Some(Fixture { tmp: TempDir(tmp) })
    }

    fn path(&self, path: &str) -> PathBuf {
        self.tmp.0.join(path)
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path(path)).unwrap_or_default()
    }

    /// A source tarball called `file`, with the directory `dir`, of that version. The perl
    /// says that it is `says`.
    fn tarball(&self, file: &str, dir: &str, version: [u32; 3], says: &str) -> PathBuf {
        let root = self.path("src").join(dir);
        std::fs::create_dir_all(&root).unwrap();
        let [a, b, c] = version;
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        write(
            "patchlevel.h",
            &format!(
                "#define PERL_REVISION {a}\n#define PERL_VERSION {b}\n#define PERL_SUBVERSION {c}\n"
            ),
        );
        write("version", &format!("{a}.{b}.{c}"));
        write("Configure", CONFIGURE);
        write(
            "perl.sh",
            &format!(
                "#!/bin/sh\n[ -z \"$PERL5LIB$PERL5OPT\" ] || exit 9\ncase \"$*\" in *Config*) echo /its/make ;; *) echo {says} ;; esac\n"
            ),
        );
        let tarball = self.path(file);
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(self.path("src"))
            .arg(dir)
            .status();
        assert!(status.unwrap().success());
        tarball
    }

    fn stable(&self) -> String {
        let file = "perl-5.42.0.tar.gz";
        let path = self.tarball(file, "perl-5.42.0", [5, 42, 0], "5.042000");
        path.to_str().unwrap().to_string()
    }

    fn devel(&self) -> String {
        let file = "perl-5.43.5.tar.gz";
        let path = self.tarball(file, "perl-5.43.5", [5, 43, 5], "5.043005");
        path.to_str().unwrap().to_string()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        cmd.arg("--config").arg(self.path("config.toml")).args(args);
        let home = self.path("home");
        for name in ["XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME"] {
            cmd.env(name, home.join(name));
        }
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(self.path("bin")).chain(std::env::split_paths(&path));
        cmd.env("HOME", &home)
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("TMPDIR", self.path("tmp"))
            .env("UPT_IT", &self.tmp.0)
            .env_remove("UPT_IT_FAIL")
            .env_remove("UPT_CONFIG")
            .env_remove("MAKEFLAGS")
            .env_remove("PERL5_PATCHPERL_PLUGIN")
            .env_remove("PERL5LIB")
            .env_remove("PERL5OPT")
            .env("no_proxy", "127.0.0.1")
            .current_dir(&self.tmp.0);
        for name in ["http_proxy", "https_proxy", "all_proxy"] {
            cmd.env(name, "http://127.0.0.1:1/");
        }
        cmd
    }

    fn run(&self, cmd: &mut Command) -> Ran {
        let out = cmd.output().expect("run upt");
        Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// Run `upt perl build` with `args`, and forget what the one before did.
    fn build(&self, args: &[&str]) -> Ran {
        self.build_failing(args, None)
    }

    fn build_failing(&self, args: &[&str], at: Option<&str>) -> Ran {
        for log in ["args", "steps"] {
            let _ = std::fs::remove_file(self.path(log));
        }
        let mut cmd = self.command(&[&["perl", "build"], args].concat());
        if let Some(at) = at {
            cmd.env("UPT_IT_FAIL", at);
        }
        self.run(&mut cmd)
    }

    /// The settings of a perl, by `upt perl info`.
    fn info(&self, name: &str) -> serde_json::Value {
        let ran = self.run(&mut self.command(&["perl", "info", "--perl", name, "--json"]));
        ran.ok();
        serde_json::from_str(&ran.stdout).unwrap()
    }

    fn exists(&self, path: &str) -> bool {
        std::fs::symlink_metadata(self.path(path)).is_ok()
    }

    /// Assert that nothing was built or registered.
    fn nothing_was_done(&self) {
        assert_eq!(self.read("args"), "");
        assert_eq!(self.read("config.toml"), CONFIG);
        assert_eq!(std::fs::read_dir(self.path("tmp")).unwrap().count(), 0);
    }
}

#[test]
fn a_perl_is_built_and_registered() {
    let Some(fixture) = Fixture::new("stable") else {
        return;
    };
    let source = fixture.stable();
    let ran = fixture.build(&[
        &source,
        "-Dusethreads",
        "-U",
        "useshrplib",
        "-Accflags=-O3",
        "-D",
        "cc=gcc -x",
        "--no-man",
        "-j",
        "3",
    ]);
    ran.ok();
    let prefix = fixture.path("home/opt/perl/5.42.0");
    let expected = format!(
        "-Dprefix={0}\n-de\n-Dusethreads\n-Uuseshrplib\n-Accflags=-O3\n-Dcc=gcc -x\n\
         -Dman1dir=none\n-Dman3dir=none\n-Aeval:scriptdir={0}/bin\n",
        prefix.display()
    );
    assert_eq!(fixture.read("args"), expected);
    let steps = fixture.read("steps");
    assert!(steps.contains("-j3"), "{steps}");
    assert!(
        steps.ends_with("install\n") && !steps.contains("test"),
        "{steps}"
    );

    let info = fixture.info("5.42.0");
    assert_eq!(info["perl"], prefix.join("bin/perl").to_str().unwrap());
    assert_eq!(info["make"], "/its/make");
    assert_eq!(info["default"], false);
    // The rest is as it was.
    assert!(fixture.read("config.toml").starts_with(CONFIG));
    let ran = fixture.run(&mut fixture.command(&["perl", "default"]));
    assert_eq!(ran.stdout, "sys\n");
    let ran = fixture.run(&mut fixture.command(&["perl", "exec", "--perl", "5.42.0"]));
    assert_eq!(ran.stdout, "5.042000\n");
    // Nothing is left of the build, and the source is still there.
    assert_eq!(std::fs::read_dir(fixture.path("tmp")).unwrap().count(), 0);
    assert!(Path::new(&source).is_file());

    // Again, there can only be another one.
    let before = fixture.read("config.toml");
    fixture
        .build(&[&source])
        .failed("`[perl.5.42.0]` is already in ");
    fixture
        .build(&[&source, "--perl", "two"])
        .failed("already exists");
    let ran = fixture.build(&[&source, "--prefix", "elsewhere"]);
    ran.failed("`[perl.5.42.0]` is already in ");
    assert_eq!(fixture.read("args"), "");
    assert_eq!(fixture.read("config.toml"), before);
    fixture
        .build(&[&source, "--perl", "two", "--prefix", "elsewhere"])
        .ok();
    let perl = fixture.path("elsewhere/bin/perl");
    assert_eq!(fixture.info("two")["perl"], perl.to_str().unwrap());
}

#[test]
fn a_development_release_needs_no_more_options() {
    let Some(fixture) = Fixture::new("devel") else {
        return;
    };
    let source = fixture.devel();
    let bin = fixture.path("home/opt/perl/5.43.5/bin");
    fixture.build(&[&source, "--test"]).ok();
    assert!(fixture.read("args").contains("\n-Dusedevel\n"));
    assert!(fixture.read("steps").contains("test\ninstall\n"));
    let link = std::fs::read_link(bin.join("perl")).unwrap();
    assert_eq!(link, Path::new("perl5.43.5"));
    assert_eq!(
        fixture.info("5.43.5")["perl"],
        bin.join("perl").to_str().unwrap()
    );

    let args = [
        "--no-symlink-devel-executables",
        "--perl",
        "bare",
        "--prefix",
        "bare",
    ];
    fixture.build(&[&[&*source], &args[..]].concat()).ok();
    assert!(!fixture.exists("bare/bin/perl"));
    let perl = fixture.path("bare/bin/perl5.43.5");
    assert_eq!(fixture.info("bare")["perl"], perl.to_str().unwrap());
}

#[test]
fn what_exists_is_found_before_anything_is_done() {
    let Some(fixture) = Fixture::new("collisions") else {
        return;
    };
    std::fs::create_dir_all(fixture.path("home/opt/perl/5.42.0")).unwrap();
    std::fs::create_dir_all(fixture.path("home/opt/perl/blead")).unwrap();
    std::fs::create_dir_all(fixture.path("empty")).unwrap();
    // None of these can be had, so it did not even try.
    for (args, why) in [
        (&["5.42.0"][..], "opt/perl/5.42.0 already exists"),
        (&["blead"], "opt/perl/blead already exists"),
        (
            &["https://127.0.0.1:1/perl-5.42.0.tar.gz"],
            "opt/perl/5.42.0 already exists",
        ),
        (&["5.40.0", "--prefix", "empty"], "empty already exists"),
        (&["5.40.0", "--perl", "sys"], "`[perl.sys]` is already in "),
        (&["5.40.0", "--perl", "default"], "reserved"),
        (&["5.40.0", "--perl", ""], "cannot be empty"),
        (
            &["https://127.0.0.1:1/x.tar.gz", "--perl", "sys"],
            "`[perl.sys]` is already in ",
        ),
        (
            &["https://127.0.0.1:1/x.tar.gz", "--prefix", "empty"],
            "empty already exists",
        ),
        (&["5.40.0", "--prefix", "a b"], "cannot be built for"),
        (&["5.40.0", "-Dprefix=/x"], "use --prefix instead"),
        (&["5.40.0", "-Dprefixexp=/x"], "use --prefix instead"),
        (
            &["5.40.0", "-Dinstallprefix=/x"],
            "changes where the perl is installed",
        ),
        (
            &["5.40.0", "-Dinstallusrbinperl"],
            "changes where the perl is installed",
        ),
        (
            &["5.40.0", "-Dsitelib=/x"],
            "would install something outside of ",
        ),
        (&["5.40.0", "-Aeval:x=y"], "is not supported"),
        (&["latest"], "is not a version"),
        (&["./none.tar.gz"], "none.tar.gz"),
    ] {
        fixture.build(args).failed(why);
        fixture.nothing_was_done();
    }
}

#[test]
fn only_one_build_gets_a_prefix() {
    let Some(fixture) = Fixture::new("concurrent") else {
        return;
    };
    let source = fixture.stable();
    let start = |args: &[&str]| {
        let mut cmd = fixture.command(&[&["perl", "build", &source], args].concat());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.spawn().unwrap()
    };
    let finish = |child: std::process::Child| {
        let out = child.wait_with_output().unwrap();
        Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    };
    std::fs::write(fixture.path("wait"), "").unwrap();
    let first = start(&[]);
    let begun = std::time::Instant::now();
    while !fixture.exists("waiting") {
        assert!(begun.elapsed().as_secs() < 30, "it does not get to make");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // It has not installed anything yet.
    let before = fixture.read("args");
    let ran = finish(start(&["--perl", "other"]));
    ran.failed("already exists (it is empty; another build can be using it");
    assert_eq!(fixture.read("args"), before);
    // The name is only taken once the first one is done.
    let second = start(&["--prefix", "elsewhere"]);
    std::fs::remove_file(fixture.path("wait")).unwrap();
    let rans = [finish(first), finish(second)];
    let failed: Vec<&Ran> = rans.iter().filter(|ran| ran.code != Some(0)).collect();
    assert_eq!(failed.len(), 1, "{}\n{}", rans[0].show(), rans[1].show());
    failed[0].failed("`[perl.5.42.0]` is already in ");
    fixture.info("5.42.0");

    // However close they are.
    let all: Vec<_> = (0..6)
        .map(|n| start(&["--perl", &format!("n{n}"), "--prefix", "same"]))
        .collect();
    let rans: Vec<Ran> = all.into_iter().map(finish).collect();
    let ok = rans.iter().filter(|ran| ran.code == Some(0)).count();
    assert_eq!(ok, 1);
    for ran in rans.iter().filter(|ran| ran.code != Some(0)) {
        ran.failed("same already exists");
    }
}

/// It can take long, and the config that was asked for can be gone by the end.
#[test]
fn a_config_that_is_gone_is_not_made_again() {
    for by_variable in [false, true] {
        let Some(fixture) = Fixture::new("gone") else {
            return;
        };
        let source = fixture.stable();
        std::fs::write(fixture.path("wait"), "").unwrap();
        let mut cmd = fixture.command(&["perl", "build", &source]);
        if by_variable {
            let with_option = cmd;
            cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
            cmd.args(["perl", "build", &source])
                .current_dir(&fixture.tmp.0);
            for (name, value) in with_option.get_envs() {
                match value {
                    Some(value) => cmd.env(name, value),
                    None => cmd.env_remove(name),
                };
            }
            cmd.env("UPT_CONFIG", fixture.path("config.toml"));
        }
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let child = cmd.spawn().unwrap();
        let begun = std::time::Instant::now();
        while !fixture.exists("waiting") {
            assert!(begun.elapsed().as_secs() < 30, "it does not get to make");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::remove_file(fixture.path("config.toml")).unwrap();
        std::fs::remove_file(fixture.path("wait")).unwrap();
        let out = child.wait_with_output().unwrap();
        let ran = Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        ran.failed("config.toml is not there anymore");
        assert!(ran.stderr.contains("was not registered"), "{}", ran.show());
        assert!(!fixture.exists("config.toml") && !fixture.exists("config.toml.lock"));
        assert!(!fixture.exists("home/XDG_CONFIG_HOME"));
        // The perl is fine.
        assert!(fixture.exists("home/opt/perl/5.42.0/bin/perl"));
    }
}

#[test]
fn registering_at_the_same_time_loses_nothing() {
    let Some(fixture) = Fixture::new("registering") else {
        return;
    };
    let names: Vec<String> = (0..24).map(|n| format!("p{n}")).collect();
    let all: Vec<_> = names
        .iter()
        .map(|name| {
            let args = [
                "perl", "register", "/bin/sh", "--make", "make", "--perl", name,
            ];
            let mut cmd = fixture.command(&args);
            cmd.stdout(std::process::Stdio::null()).spawn().unwrap()
        })
        .collect();
    for mut child in all {
        assert!(child.wait().unwrap().success());
    }
    let ran = fixture.run(&mut fixture.command(&["perl", "list"]));
    ran.ok();
    for name in &names {
        assert!(
            ran.stdout.lines().any(|line| line == name),
            "{name}: {}",
            ran.show()
        );
    }
    let config = fixture.read("config.toml");
    assert!(config.starts_with(CONFIG), "{config}");
}

#[test]
fn the_environment_cannot_have_it_installed_elsewhere() {
    let Some(fixture) = Fixture::new("redirect") else {
        return;
    };
    let source = fixture.stable();
    let staging = fixture.path("staging");
    let redirect = format!("DESTDIR={}", staging.display());
    for (n, (name, value, tells)) in [
        ("PERL_BUILD_INSTALL_OPTIONS", &*redirect, true),
        (
            "PERL_BUILD_COMPILE_OPTIONS",
            &format!("install {redirect}"),
            true,
        ),
        ("DESTDIR", staging.to_str().unwrap(), true),
        ("MAKEFLAGS", &format!(" -- {redirect}"), false),
        ("GNUMAKEFLAGS", &redirect, true),
    ]
    .into_iter()
    .enumerate()
    {
        let perl = format!("p{n}");
        let args = ["perl", "build", &source, "--perl", &perl, "--prefix", &perl];
        let ran = fixture.run(fixture.command(&args).env(name, value));
        ran.ok();
        assert!(!staging.exists(), "{name}: {}", ran.show());
        assert!(fixture.exists(&format!("{perl}/bin/perl")), "{name}");
        let warning = format!("warning: {name} in the environment is ignored");
        assert_eq!(
            ran.stderr.contains(&warning),
            tells,
            "{name}: {}",
            ran.show()
        );
    }
    // That is still what this one does.
    let args = ["perlbuild", &source, "compat"];
    let mut cmd = fixture.command(&args);
    fixture
        .run(cmd.env("PERL_BUILD_INSTALL_OPTIONS", &redirect))
        .ok();
    assert!(!fixture.exists("compat/bin/perl"));
    assert!(staging.is_dir());
}

/// Whether there is a config yet, and whoever makes it.
#[test]
fn one_name_is_registered_once_and_never_lost() {
    let Some(fixture) = Fixture::new("one-name") else {
        return;
    };
    // At the default location, where each of them would write the starter file.
    let config = fixture.path("home/XDG_CONFIG_HOME/upt/config.toml");
    let start = |args: &[&str]| {
        let with_config = fixture.command(args);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_upt"));
        cmd.args(args).current_dir(&fixture.tmp.0);
        for (name, value) in with_config.get_envs() {
            match value {
                Some(value) => cmd.env(name, value),
                None => cmd.env_remove(name),
            };
        }
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        cmd.spawn().unwrap()
    };
    for round in 0..8 {
        let _ = std::fs::remove_file(&config);
        let register = |name: &str| {
            start(&[
                "perl", "register", "/bin/sh", "--make", "make", "--perl", name,
            ])
        };
        let mut same: Vec<_> = (0..8).map(|_| register("same")).collect();
        let mut others: Vec<_> = (0..8).map(|n| register(&format!("o{n}"))).collect();
        // These only read it, or make it.
        let mut readers: Vec<_> = (0..8).map(|_| start(&["perl", "list"])).collect();
        let ok = |all: &mut Vec<std::process::Child>| {
            let all = all.iter_mut().map(|child| child.wait().unwrap());
            all.filter(|status| status.success()).count()
        };
        assert_eq!(ok(&mut same), 1, "round {round}");
        assert_eq!(ok(&mut others), 8, "round {round}");
        assert_eq!(ok(&mut readers), 8, "round {round}");
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.starts_with("# upt configuration."), "{text}");
        assert_eq!(
            text.matches("[perl.same]").count(),
            1,
            "round {round}: {text}"
        );
        assert_eq!(
            text.matches("\n[perl.o").count(),
            8,
            "round {round}: {text}"
        );
    }
}

/// What is set for another perl can keep this one from running.
#[test]
fn the_environment_of_another_perl_does_not_matter() {
    let Some(fixture) = Fixture::new("environment") else {
        return;
    };
    let source = fixture.stable();
    let mut cmd = fixture.command(&["perl", "build", &source]);
    cmd.env("PERL5LIB", "/other/lib").env("PERL5OPT", "-MOther");
    fixture.run(&mut cmd).ok();
    assert_eq!(fixture.info("5.42.0")["make"], "/its/make");
}

#[test]
fn a_perl_that_failed_is_not_registered() {
    let Some(fixture) = Fixture::new("failed") else {
        return;
    };
    let source = fixture.stable();
    for at in ["Configure", "make", "test"] {
        let ran = fixture.build_failing(&[&source, "--test"], Some(at));
        ran.failed("building perl from ");
        assert_eq!(fixture.read("config.toml"), CONFIG);
        assert!(!fixture.exists("home/opt/perl/5.42.0"), "{at}");
        // To look at it.
        assert!(
            ran.stderr
                .contains("note: what there is of the build is in ")
        );
    }
    // So another try is not in the way of itself, unless something is there.
    let ran = fixture.build_failing(&[&source], Some("install"));
    ran.failed("is incomplete, and has to be removed to try again");
    assert_eq!(fixture.read("config.toml"), CONFIG);
    fixture.build(&[&source]).failed("already exists");

    // One that is not what it should be, or does not run.
    let wrong = fixture.tarball("wrong.tar.gz", "perl-5.42.1", [5, 42, 1], "5.040000");
    let ran = fixture.build(&[wrong.to_str().unwrap()]);
    ran.failed("is version 5.040000, and not 5.042001");
    assert!(ran.stderr.contains("`upt perl register`"), "{}", ran.show());
    let bad = fixture.tarball("bad.tar.gz", "perl-5.42.2", [5, 42, 2], "x; exit 3");
    fixture
        .build(&[bad.to_str().unwrap()])
        .failed("does not run");
    assert_eq!(fixture.read("config.toml"), CONFIG);

    // A config that cannot be added to is noticed first.
    std::fs::write(fixture.path("config.toml"), "perl = { }\n").unwrap();
    let other = fixture.tarball("o.tar.gz", "perl-5.42.4", [5, 42, 4], "5.042004");
    fixture
        .build(&[other.to_str().unwrap()])
        .failed("config.toml");
    assert_eq!(fixture.read("args"), "");
}

#[test]
fn the_name_is_that_of_the_version_in_the_source() {
    let Some(fixture) = Fixture::new("names") else {
        return;
    };
    // Whatever the file is called.
    let file = fixture.tarball("x.tgz", "perl-5.42.0-RC1", [5, 42, 0], "5.042000");
    fixture.build(&[file.to_str().unwrap()]).ok();
    assert!(fixture.exists("home/opt/perl/5.42.0-RC1/bin/perl"));
    fixture.info("5.42.0-RC1");

    let snapshot = fixture.tarball("s.tar.gz", "perl5-abc", [5, 43, 5], "5.043005");
    let snapshot = snapshot.to_str().unwrap();
    for more in [&[][..], &["--perl", "x"], &["--prefix", "x"]] {
        let ran = fixture.build(&[&[snapshot], more].concat());
        ran.failed("it takes both --perl and --prefix");
        assert_eq!(fixture.read("args"), "");
    }
    fixture
        .build(&[snapshot, "--perl", "x", "--prefix", "x"])
        .ok();
    assert!(fixture.exists("x/bin/perl5.43.5") && fixture.exists("x/bin/perl"));

    // This is only known once it is unpacked.
    std::fs::create_dir_all(fixture.path("home/opt/perl/5.42.7")).unwrap();
    let file = fixture.tarball("y.tgz", "perl-5.42.7", [5, 42, 7], "5.042007");
    fixture
        .build(&[file.to_str().unwrap()])
        .failed("already exists");
    assert_eq!(fixture.read("args"), "");
}

#[test]
fn directories_that_are_given_are_kept() {
    let Some(fixture) = Fixture::new("dirs") else {
        return;
    };
    fixture.stable();
    let base = serve(&fixture, "5.42.0");
    let url = format!("{base}perl-5.42.0.tar.gz?token=x");
    fixture
        .build(&[&url, "--build-dir", "b", "--tarball-dir", "t"])
        .ok();
    assert!(fixture.exists("b/perl-5.42.0/Makefile"));
    assert!(fixture.exists("t/perl-5.42.0.tar.gz"));
    assert_eq!(std::fs::read_dir(fixture.path("tmp")).unwrap().count(), 0);
    fixture.info("5.42.0");
}

/// Serve the files of the fixture, and a MetaCPAN API that has the one release `version`.
/// Returns the URL.
fn serve(fixture: &Fixture, version: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let release = serde_json::json!({"took": 1, "timed_out": false, "hits": {
        "total": 1,
        "hits": [{"_source": {
            "name": format!("perl-{version}"),
            "distribution": "perl",
            "version": "5.042000",
            "download_url": format!("{base}perl-{version}.tar.gz"),
        }}],
    }});
    let dir = fixture.tmp.0.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut first, mut line, mut length) = (String::new(), String::new(), 0);
            reader.read_line(&mut first).unwrap();
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                line.clear();
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let path = first.split(' ').nth(1).unwrap().split('?').next().unwrap();
            let body = match path {
                "/v1/release/_search" => Some(release.to_string().into_bytes()),
                path => std::fs::read(dir.join(&path[1..])).ok(),
            };
            let status = if body.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = body.unwrap_or_default();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    base
}

#[test]
fn a_version_is_looked_up_on_cpan() {
    let Some(fixture) = Fixture::new("cpan") else {
        return;
    };
    fixture.stable();
    let base = serve(&fixture, "5.42.0");
    let config = format!("{CONFIG}\n[cpan]\nmetacpan-base-url = \"{base}v1/\"\n");
    std::fs::write(fixture.path("config.toml"), &config).unwrap();
    // It has only one, and must not take that for another.
    fixture
        .build(&["5.40.0"])
        .failed("there is no perl 5.40.0 on CPAN");
    assert_eq!(fixture.read("args"), "");
    fixture.build(&["perl-5.42.0"]).ok();
    assert!(fixture.exists("home/opt/perl/5.42.0/bin/perl"));
    fixture.info("5.42.0");

    // By another way to write it, the name is only known once it is found.
    fixture
        .build(&["5.042000"])
        .failed("`[perl.5.42.0]` is already in ");
    fixture
        .build(&["5.042000", "--perl", "n", "--prefix", "n"])
        .ok();
}

#[test]
fn it_is_patched_like_the_config_says() {
    use std::os::unix::fs::PermissionsExt;
    let Some(fixture) = Fixture::new("patch") else {
        return;
    };
    let source = fixture.stable();
    let patchperl = fixture.path("bin/patchperl");
    let script = "#!/bin/sh\necho \"patched $PERL5_PATCHPERL_PLUGIN\" >> \"$UPT_IT/steps\"\n";
    std::fs::write(&patchperl, script).unwrap();
    std::fs::set_permissions(&patchperl, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (n, (mode, patched)) in [("off", false), ("external", true), ("auto", true)]
        .into_iter()
        .enumerate()
    {
        let config = format!("[perlbuild]\npatch-perl = \"{mode}\"\n");
        std::fs::write(fixture.path("config.toml"), config).unwrap();
        let name = format!("p{n}");
        let args = [
            &*source,
            "--patches",
            "Asan",
            "--perl",
            &name,
            "--prefix",
            &name,
        ];
        fixture.build(&args).ok();
        let steps = fixture.read("steps");
        assert_eq!(
            steps.starts_with("patched Asan\n"),
            patched,
            "{mode}: {steps}"
        );
    }
}

/// `upt perlbuild` shares this, and has other defaults.
#[test]
fn perlbuild_is_as_it_was() {
    let Some(fixture) = Fixture::new("compat") else {
        return;
    };
    let source = fixture.stable();
    let args = ["perlbuild", "-Uy", "-Dx", "--noman", "-j2", &source, "made"];
    // It takes what is there, and does not register anything.
    std::fs::create_dir_all(fixture.path("made")).unwrap();
    fixture.run(&mut fixture.command(&args)).ok();
    let prefix = fixture.path("made");
    let expected = format!(
        "-Dprefix={0}\n-de\n-Dx\n-Uy\n-Dman1dir=none\n-Dman3dir=none\n\
         -Aeval:scriptdir={0}/bin\n",
        prefix.display()
    );
    assert_eq!(fixture.read("args"), expected);
    assert!(fixture.exists("made/bin/perl"));
    assert_eq!(fixture.read("config.toml"), CONFIG);
    // Nor does it know what a development release takes.
    let devel = fixture.devel();
    let ran = fixture.run(&mut fixture.command(&["perlbuild", &devel, "other"]));
    ran.failed("Configure");
}
