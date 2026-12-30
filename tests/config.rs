//! Integration tests for which config file is used: `--config`, `UPT_CONFIG` and the default.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A self-deleting scratch directory under the system temp dir, with an empty home.
struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn ok(&self, stdout: &str) {
        assert_eq!(self.code, Some(0), "{}", self.stderr);
        assert_eq!(self.stdout, stdout);
    }

    fn failed(&self, message: &str) {
        assert_eq!(self.code, Some(1), "{}\n{}", self.stdout, self.stderr);
        assert!(self.stderr.contains(message), "{message}: {}", self.stderr);
        assert_eq!(self.stdout, "");
    }
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("upt-config-it-{tag}-{}-{nanos}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        Fixture(std::path::absolute(dir).unwrap())
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    /// Write a config that has only the perl `name`, which is what [`Self::names`] tells it by.
    fn config(&self, path: &str, name: &str) -> PathBuf {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("[perl.{name}]\nperl = \"/{name}\"\n")).unwrap();
        path
    }

    /// The default one. This is where it is on Linux, and the others only have tests that
    /// find it themselves.
    fn default(&self) -> PathBuf {
        self.path("home/config/upt/config.toml")
    }

    fn command_for(&self, program: &Path, args: &[&str]) -> Command {
        let home = self.path("home");
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&self.0)
            .env_remove("UPT_CONFIG")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("APPDATA", home.join("config"))
            .env("LOCALAPPDATA", home.join("local"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"));
        cmd
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_for(Path::new(env!("CARGO_BIN_EXE_upt")), args)
    }

    fn run(&self, cmd: &mut Command) -> Ran {
        let out = cmd.output().expect("run upt");
        Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }
}

const LIST: [&str; 2] = ["perl", "list"];

#[test]
fn the_option_goes_before_the_environment() {
    let fixture = Fixture::new("order");
    let option = fixture.config("option.toml", "option");
    let variable = fixture.config("dir/variable.toml", "variable");
    let both = [&["--config", option.to_str().unwrap()], &LIST[..]].concat();
    let joined = format!("--config={}", option.display());
    let joined = [&[&*joined], &LIST[..]].concat();

    fixture
        .run(fixture.command(&LIST).env("UPT_CONFIG", &variable))
        .ok("variable\n");
    fixture
        .run(
            fixture
                .command(&LIST)
                .env("UPT_CONFIG", "dir/variable.toml"),
        )
        .ok("variable\n");
    for args in [&both, &joined] {
        fixture.run(&mut fixture.command(args)).ok("option\n");
        // Whatever is wrong with the other.
        for other in [variable.to_str().unwrap(), "", "/no/such/file"] {
            fixture
                .run(fixture.command(args).env("UPT_CONFIG", other))
                .ok("option\n");
        }
    }
    // The default one was not even made.
    assert!(!fixture.path("home/config").exists());
    assert_eq!(std::fs::read_dir(fixture.path("dir")).unwrap().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_default_one_is_made() {
    let fixture = Fixture::new("default");
    fixture.run(&mut fixture.command(&LIST)).ok("");
    let text = std::fs::read_to_string(fixture.default()).unwrap();
    assert!(text.starts_with("# upt configuration."), "{text}");
    fixture.config("home/config/upt/config.toml", "standard");
    fixture.run(&mut fixture.command(&LIST)).ok("standard\n");
    // Without XDG_CONFIG_HOME, it is where that would be.
    fixture.config("home/.config/upt/config.toml", "dot");
    fixture
        .run(fixture.command(&LIST).env_remove("XDG_CONFIG_HOME"))
        .ok("dot\n");
}

#[test]
fn one_that_is_asked_for_has_to_be_there() {
    let fixture = Fixture::new("missing");
    let missing = fixture.path("none/config.toml");
    let missing = missing.to_str().unwrap();
    let message = |source| format!("the config file {missing} does not exist (from {source})");
    for args in [
        &LIST[..],
        &["perl", "register", "/bin/sh", "--perl", "x"],
        &["which", "help"],
    ] {
        let ran = fixture.run(fixture.command(args).env("UPT_CONFIG", missing));
        ran.failed(&message("UPT_CONFIG"));
        let ran = fixture.run(&mut fixture.command(&[&["--config", missing], args].concat()));
        ran.failed(&message("--config"));
        let ran = fixture.run(fixture.command(args).env("UPT_CONFIG", ""));
        ran.failed("UPT_CONFIG is empty");
        let ran = fixture.run(&mut fixture.command(&[&["--config="], args].concat()));
        ran.failed("--config is empty");
    }
    // Neither is made, and nor is the default one instead.
    assert!(!fixture.path("none").exists());
    assert!(!fixture.path("home/config").exists());

    // What else can be wrong is told as before.
    std::fs::write(fixture.path("bad.toml"), "[perl\n").unwrap();
    std::fs::write(fixture.path("unknown.toml"), "[nope]\n").unwrap();
    for (path, message) in [
        ("bad.toml", "failed to parse config file bad.toml"),
        ("unknown.toml", "failed to parse config file unknown.toml"),
        ("home", "failed to read config file home"),
    ] {
        fixture
            .run(fixture.command(&LIST).env("UPT_CONFIG", path))
            .failed(message);
        fixture
            .run(&mut fixture.command(&["--config", path, "perl", "list"]))
            .failed(message);
    }
}

#[test]
fn it_is_the_one_that_is_changed() {
    let fixture = Fixture::new("changed");
    let config = fixture.config("mine.toml", "one");
    let perl = env!("CARGO_BIN_EXE_upt");
    for args in [
        &["perl", "register", perl, "--make", "make", "--perl", "two"][..],
        &["perl", "select", "--perl", "two"],
    ] {
        let ran = fixture.run(fixture.command(args).env("UPT_CONFIG", &config));
        assert_eq!(ran.code, Some(0), "{}", ran.stderr);
        assert!(ran.stdout.contains("mine.toml"), "{}", ran.stdout);
    }
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(
        text.contains("[perl.one]") && text.contains("[perl.two]"),
        "{text}"
    );
    assert!(text.contains("default = \"two\""), "{text}");
    assert!(!fixture.path("home/config").exists());
    // The cache is still where it was.
    if cfg!(target_os = "linux") {
        assert!(fixture.path("home/cache/upt").is_dir());
    }
}

#[test]
fn help_and_completions_do_not_need_it() {
    let fixture = Fixture::new("help");
    for value in ["/no/such/config.toml", ""] {
        for args in [
            &["help"][..],
            &["--help"],
            &["help", "cpan"],
            &["cpan", "install", "--help"],
            &["perl", "build", "-h"],
            &["perlbuild", "--help"],
            &["which", "-h"],
            &["perl", "help", "build"],
            &["cpan", "help", "install"],
            &["dist", "help"],
            &["completions", "bash"],
            &["--version"],
        ] {
            let ran = fixture.run(fixture.command(args).env("UPT_CONFIG", value));
            assert_eq!(ran.code, Some(0), "{args:?}: {}", ran.stderr);
            assert!(
                !ran.stdout.is_empty() && ran.stderr.is_empty(),
                "{args:?}: {}",
                ran.stderr
            );
        }
        let ran = fixture.run(fixture.command(&[]).env("UPT_CONFIG", value));
        assert_eq!(ran.code, Some(2));
        assert!(ran.stderr.contains("Usage:"), "{}", ran.stderr);
        // These are not, although it is in there.
        // If one ever goes on, there is nothing for it to build.
        for args in [
            &["perl", "exec", "--", "--help"][..],
            &[
                "perlbuild",
                "--build-dir",
                "--help",
                "./none.tar.gz",
                "made",
            ],
            &["perlbuild", "-D", "-h", "./none.tar.gz", "made"],
            &["perl", "build", "./none.tar.gz", "-D", "--help"],
        ] {
            let ran = fixture.run(fixture.command(args).env("UPT_CONFIG", value));
            ran.failed(match value {
                "" => "UPT_CONFIG is empty",
                _ => "does not exist (from UPT_CONFIG)",
            });
        }
    }
    assert!(!fixture.path("home/config").exists());
    let ran = fixture.run(
        fixture
            .command(&["help"])
            .env("UPT_CONFIG", "/no/such/config.toml"),
    );
    assert!(
        ran.stdout.contains("/no/such/config.toml"),
        "{}",
        ran.stdout
    );
}

/// By that name, there is no `--config`.
#[cfg(unix)]
#[test]
fn drop_in_replacements_use_it() {
    let fixture = Fixture::new("legacy");
    let program = fixture.path("perl-build");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_upt"), &program).unwrap();
    std::fs::write(
        fixture.path("c.toml"),
        "[perlbuild]\npatch-perl = \"internal\"\n",
    )
    .unwrap();
    let run = |args: &[&str], value: &str| {
        fixture.run(fixture.command_for(&program, args).env("UPT_CONFIG", value))
    };
    let ran = run(&["--version"], "c.toml");
    assert!(
        ran.stdout.contains("patch-perl mode: internal"),
        "{}",
        ran.stdout
    );
    let ran = run(&["--version"], "none.toml");
    ran.failed("perl-build: the config file none.toml does not exist (from UPT_CONFIG)");
    assert_eq!(run(&["--help"], "none.toml").code, Some(0));
    // The one is help, and the other would be a build.
    let ran = run(
        &["--build-dir", "--help", "./none.tar.gz", "made"],
        "none.toml",
    );
    ran.failed("the config file none.toml does not exist (from UPT_CONFIG)");
}

/// They can be somewhere else, and run `upt` themselves.
#[cfg(target_os = "linux")]
#[test]
fn external_commands_get_the_one_that_is_used() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("external");
    let script = fixture.path("bin/upt-nested");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"${UPT_CONFIG-none}\"\ncd /\n\"$UPT\" perl list\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let dirs = std::iter::once(fixture.path("bin")).chain(std::env::split_paths(&path));
    let path = std::env::join_paths(dirs).unwrap();
    let mine = fixture.config("mine.toml", "mine");
    let other = fixture.config("other.toml", "other");
    let run = |args: &[&str], value: Option<&str>| {
        let mut cmd = fixture.command(args);
        cmd.env("PATH", &path);
        if let Some(value) = value {
            cmd.env("UPT_CONFIG", value);
        }
        fixture.run(&mut cmd)
    };
    run(&["nested"], Some("mine.toml")).ok(&format!("{}\nmine\n", mine.display()));
    let ran = run(&["--config", "other.toml", "nested"], Some("mine.toml"));
    ran.ok(&format!("{}\nother\n", other.display()));
    run(&["nested"], None).ok(&format!("{}\n", fixture.default().display()));
    // It has none if that cannot be made, and the one in there gets by without it as well.
    std::fs::remove_dir_all(fixture.path("home/config")).unwrap();
    std::fs::create_dir(fixture.path("home/config")).unwrap();
    let mode = |mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(fixture.path("home/config"), permissions).unwrap();
    };
    mode(0o555);
    if std::fs::write(fixture.path("home/config/x"), "").is_err() {
        run(&["nested"], None).ok("none\n");
    }
    mode(0o755);
}
