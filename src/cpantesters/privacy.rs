//! What does not go into a report: reports are public, and cannot be taken back.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

const HIDDEN: &str = "***";

/// The environment variables in a report: those that can make a difference to perl, or to
/// how something is configured, built or tested. Any other can be about anything, whatever
/// it is called.
const WANTED: &[&str] = &[
    // For perl.
    "PERL",
    "PERL5LIB",
    "PERL5OPT",
    "PERL5SHELL",
    "PERLIO",
    "PERLLIB",
    "PERL_BADLANG",
    "PERL_DESTRUCT_LEVEL",
    "PERL_DL_NONLAZY",
    "PERL_HASH_SEED",
    "PERL_PERTURB_KEYS",
    "PERL_RAND_SEED",
    "PERL_SIGNALS",
    "PERL_SKIP_LOCALE_INIT",
    "PERL_UNICODE",
    "PERL_USE_UNSAFE_INC",
    // For what builds with it, and where that goes.
    "INSTALL_BASE",
    "PERL_AUTOINSTALL",
    "PERL_EXTUTILS_AUTOINSTALL",
    "PERL_LOCAL_LIB_ROOT",
    "PERL_MB_OPT",
    "PERL_MM_OPT",
    "PERL_MM_SHEBANG",
    "PERL_MM_USE_DEFAULT",
    "PERLBREW_PERL",
    "PERLBREW_ROOT",
    "PERLBREW_VERSION",
    "PLENV_ROOT",
    "PLENV_VERSION",
    "PREFIX",
    "PUREPERL_ONLY",
    // For tests.
    "AUTHOR_TESTING",
    "AUTOMATED_TESTING",
    "EXTENDED_TESTING",
    "NO_NETWORK_TESTING",
    "NONINTERACTIVE_TESTING",
    "NON_INTERACTIVE",
    "RELEASE_TESTING",
    "SMOKE_TESTING",
    "HARNESS_ACTIVE",
    "HARNESS_IGNORE_EXIT",
    "HARNESS_NOTTY",
    "HARNESS_OPTIONS",
    "HARNESS_PERL",
    "HARNESS_PERL_SWITCHES",
    "HARNESS_SUBCLASS",
    "HARNESS_TIMER",
    "HARNESS_VERBOSE",
    "HARNESS_VERSION",
    "TEST_FILES",
    "TEST_JOBS",
    "TEST_VERBOSE",
    // For compilers and `make`.
    "CC",
    "CCFLAGS",
    "CFLAGS",
    "CPPFLAGS",
    "CXX",
    "CXXFLAGS",
    "INCLUDE",
    "LD",
    "LDFLAGS",
    "LD_LIBRARY_PATH",
    "LIB",
    "MAKE",
    "MAKEFLAGS",
    // For everything.
    "COMSPEC",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_COLLATE",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "NUMBER_OF_PROCESSORS",
    "PATH",
    "PROCESSOR_IDENTIFIER",
    "SHELL",
    "TEMP",
    "TERM",
    "TMPDIR",
    "TZ",
];

/// The names of environment variables that have something secret, wherever that shows up.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "(?i)TOKEN|SECRET|PASSW|PASSPHRASE|PASSCODE|CREDENTIAL|COOKIE|SESSION_?(?:ID|KEY)|SESSID|\
         AUTHORIZATION|BEARER|API_?KEY|(?:^|_)(?:KEY|PASS|AUTH|PAT|JWT|CREDS)(?:_|$)|_PWD$",
    )
    .unwrap()
});

/// Whether the environment variable `name` is for a report.
pub fn is_wanted(name: &str) -> bool {
    // They are not case-sensitive there.
    let upper = cfg!(windows).then(|| name.to_uppercase());
    WANTED.contains(&upper.as_deref().unwrap_or(name))
}

static USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"([A-Za-z][A-Za-z0-9+.-]*://)[^\s/?#'"<>]*@"#).unwrap());

/// The rest of the line of a header, as a trace of HTTP requests has them.
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)\b((?:(?:proxy-)?authorization|(?:set-)?cookie2?|x-[a-z-]*(?:key|token|auth|secret|session))\s*[:=]\s*)[^\s:].*$",
    )
    .unwrap()
});

static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}").unwrap());

/// What a value that is secret is called, in code, JSON, a URL and so on.
const KEY: &str = r#"(?im)\b([a-z0-9_-]*(?:password|passwd|passphrase|passcode|secret|token|cookie|session[_-]?(?:id|key)|sessid|api[_-]?key|access[_-]?key|private[_-]?key|authorization|credentials?|signature)["']?"#;

/// A value in quotes, up to the one that is not escaped, or else the end of the line.
const QUOTED: &str = r#""(?:[^"\\\n]|\\.)*(?:"|\\?$)|'(?:[^'\\\n]|\\.)*(?:'|\\?$)"#;

/// Such a name with a value.
static ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"{KEY}\s*(?:=>|=|:\s)\s*)({QUOTED}|[^\s"'&;,<>=:~][^\s"'&;,<>]*)"#
    ))
    .unwrap()
});

/// The same in JSON without spaces. Without a quote, it could be the name of a module.
static ASSIGNED_JSON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"{KEY}:)({QUOTED})"#)).unwrap());

/// Hides what is secret in text.
pub struct Filter {
    /// The values that are, the longest first, as one can be a part of another.
    values: Vec<String>,
}

impl Filter {
    /// One for what is secret in the `environment`.
    pub fn new(environment: &BTreeMap<String, String>) -> Self {
        let mut values: Vec<String> = environment
            .iter()
            // A shorter one is no secret, and is found all over the place.
            .filter(|(name, value)| SECRET.is_match(name) && value.trim().len() >= 6)
            .map(|(_, value)| value.trim().to_string())
            .collect();
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self { values }
    }

    pub fn text(&self, text: &str) -> String {
        let mut text = text.to_string();
        for value in &self.values {
            text = text.replace(value, HIDDEN);
        }
        for regex in [&USERINFO, &HEADER, &BEARER, &ASSIGNED, &ASSIGNED_JSON] {
            let end = if std::ptr::eq(regex, &USERINFO) {
                "@"
            } else {
                ""
            };
            let hidden = regex.replace_all(&text, format!("${{1}}{HIDDEN}{end}"));
            text = hidden.into_owned();
        }
        text
    }

    /// The part of the `environment` that belongs into a report.
    pub fn environment(&self, environment: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        environment
            .iter()
            .filter(|(name, _)| is_wanted(name))
            .map(|(name, value)| (name.clone(), self.text(value)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(all: &[(&str, &str)]) -> BTreeMap<String, String> {
        all.iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn secrets_are_hidden_wherever_they_are() {
        let filter = Filter::new(&environment(&[
            ("GITHUB_TOKEN", "abc123xyz"),
            ("LONGER_SECRET", "abc123xyz-and-more"),
            ("MY_KEY", "1"),
            ("AUTHOR_TESTING", "abcdefgh"),
            ("HOME", "/home/me"),
        ]));
        for (text, expected) in [
            ("got abc123xyz", "got ***"),
            ("got abc123xyz-and-more", "got ***"),
            ("1 of 1", "1 of 1"),
            ("abcdefgh /home/me", "abcdefgh /home/me"),
            ("http://me:pw@host/x and more", "http://***@host/x and more"),
            ("ftp://me@host", "ftp://***@host"),
            ("http://host/a@b", "http://host/a@b"),
            (
                "Authorization: Basic Zm9v\nnext",
                "Authorization: ***\nnext",
            ),
            ("?X-Amz-Signature=ff&x=1", "?X-Amz-Signature=***&x=1"),
            ("password='open sesame' x", "password=*** x"),
            ("cookie=ab12; Path=/", "cookie=***"),
            ("Authorization:Basic Zm9v", "Authorization:***"),
            ("authorization=Basic Zm9v", "authorization=***"),
            ("HTTP::Cookie::Jar is there", "HTTP::Cookie::Jar is there"),
            ("> Cookie: a=b; c=d\n> Host: x", "> Cookie: ***\n> Host: x"),
            ("Set-Cookie: a=b; HttpOnly", "Set-Cookie: ***"),
            ("X-Auth-Token: ab12 cd", "X-Auth-Token: ***"),
            ("with Bearer abcdef.123456", "with Bearer ***"),
            ("PERL_SESSION_ID=ab12", "PERL_SESSION_ID=***"),
            (
                "{\"session_id\":\"ab12\",\"n\":1}",
                "{\"session_id\":***,\"n\":1}",
            ),
            ("'api_key' => 'ab12',", "'api_key' => ***,"),
            ("credentials: ab12", "credentials: ***"),
            // These are about something else.
            ("t/cookie.t .. ok", "t/cookie.t .. ok"),
            ("ok 1 - token == 3", "ok 1 - token == 3"),
            ("HTTP::Cookies 6.10", "HTTP::Cookies 6.10"),
            ("cp lib/My/Secret.pm blib", "cp lib/My/Secret.pm blib"),
            ("Foo::Token::Bar", "Foo::Token::Bar"),
            ("Foo::Token is up to date.", "Foo::Token is up to date."),
        ] {
            assert_eq!(filter.text(text), expected);
        }
    }

    #[test]
    fn quoted_values_are_hidden_to_their_end() {
        let filter = Filter::new(&environment(&[]));
        for (text, hidden) in [
            // JSON, compact and spaced.
            (
                r#"{"password":"abc\"tail","n":1}"#,
                r#"{"password":***,"n":1}"#,
            ),
            (
                r#"{"password": "abc\"tail", "n": 1}"#,
                r#"{"password": ***, "n": 1}"#,
            ),
            (r#"{"password" : "a\"b\"tail"}"#, r#"{"password" : ***}"#),
            // The backslash is what is escaped, so the value ends there.
            (
                r#"{"token":"abc\\","n":"kept"}"#,
                r#"{"token":***,"n":"kept"}"#,
            ),
            (
                r#"{"token": "abc\\", "n": "kept"}"#,
                r#"{"token": ***, "n": "kept"}"#,
            ),
            (r#"{"token":"abc\\\"tail","n":1}"#, r#"{"token":***,"n":1}"#),
            (r#"{"token":"","n":"kept"}"#, r#"{"token":***,"n":"kept"}"#),
            // Perl, a shell and the like.
            (
                r"'secret' => 'abc\'tail', n => 1",
                "'secret' => ***, n => 1",
            ),
            (r#"secret => "abc\"tail", n => 1"#, "secret => ***, n => 1"),
            (r"{'secret':'abc\'tail','n':1}", "{'secret':***,'n':1}"),
            (r#"API_KEY="abc\"tail" make"#, "API_KEY=*** make"),
            // The other kind of quote does not end it.
            (r#"password="it's tail" x"#, "password=*** x"),
            // Nor does the end of the line leave any of it.
            ("password=\"abc tail\nnext", "password=***\nnext"),
            (
                "{\"password\":\"abc\\\"tail\\\nnext",
                "{\"password\":***\nnext",
            ),
        ] {
            assert_eq!(filter.text(text), hidden, "{text}");
        }
    }

    #[test]
    fn what_is_called_like_a_secret_is_one() {
        let hides = |name: &str| {
            let filter = Filter::new(&environment(&[(name, "ab12cd34")]));
            filter.text("x ab12cd34 y") == "x *** y"
        };
        for name in [
            "PERL_API_COOKIE",
            "PERL_SESSION_ID",
            "PHPSESSID",
            "INTEGRATION_TEST_COOKIE",
            "HTTP_AUTHORIZATION",
            "DB_PWD",
            "MY_CREDS",
            "github_token",
        ] {
            assert!(hides(name), "{name}");
        }
        for name in [
            "PWD",
            "OLDPWD",
            "GIT_AUTHOR_NAME",
            "XDG_SESSION_TYPE",
            "DESKTOP_SESSION",
            "KEYBOARD",
        ] {
            assert!(!hides(name), "{name}");
        }
    }

    #[test]
    fn only_what_matters_of_the_environment_is_kept() {
        let kept = [
            ("PERL5LIB", "/lib"),
            ("PERL_MM_OPT", "X=https://***@host/"),
            ("AUTOMATED_TESTING", "1"),
            ("HARNESS_OPTIONS", "j4"),
            ("PATH", "/bin:/***"),
            ("LC_ALL", "C"),
        ];
        let mut all = environment(&kept);
        all.extend(environment(&[
            ("PERL_MM_OPT", "X=https://me:pw@host/"),
            ("PATH", "/bin:/abc123xyz"),
            ("PERL_API_TOKEN", "abc123xyz"),
            ("PERL_API_COOKIE", "a"),
            ("PERL_SESSION_ID", "b"),
            ("PERL_CPANM_OPT", "--mirror https://private.example/"),
            ("PERL_WHATEVER", "c"),
            ("MY_HARNESS", "d"),
            ("INTEGRATION_TEST_COOKIE", "e"),
            ("INTEGRATION_TEST_HOST", "private.example"),
            ("LC_PRIVATE", "f"),
            ("AWS_PROFILE", "work"),
            ("HOME", "/home/me"),
        ]));
        assert_eq!(Filter::new(&all).environment(&all), environment(&kept));
        // None of these would be there if it is.
        for name in WANTED {
            assert!(!SECRET.is_match(name), "{name}");
        }
    }
}
