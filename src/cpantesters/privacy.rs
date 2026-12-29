//! What does not go into a report: reports are public, and cannot be taken back.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::{Captures, Regex};

const HIDDEN: &str = "***";

/// The environment variables in a report, which are those in one of `CPAN::Reporter`.
static WANTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "HARNESS|LC_|PERL|_TEST|^(?:CCFLAGS|COMSPEC|INCLUDE|INSTALL_BASE|LANG|LANGUAGE|\
         LD_LIBRARY_PATH|LDFLAGS|LIB|NON_INTERACTIVE|NUMBER_OF_PROCESSORS|PATH|PREFIX|\
         PROCESSOR_IDENTIFIER|SHELL|TERM|TEMP|TMPDIR)$",
    )
    .unwrap()
});

/// The names of environment variables that have something secret.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "(?i)TOKEN|SECRET|PASSW|PASSPHRASE|CREDENTIAL|API_?KEY|(?:^|_)(?:KEY|PASS|AUTH|PAT)(?:_|$)",
    )
    .unwrap()
});

/// The settings of CPAN clients. They make no difference to a build, but can have the
/// address of a mirror that is not public.
static CLIENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^PERL_(?:CPANM|CPANPLUS|CPAN|CARTON|CPM|CPANFILE)_").unwrap());

/// Whether the environment variable `name` is not for a report, even if it has `PERL` in its
/// name. `perl -V` would show those.
pub fn is_private(name: &str) -> bool {
    SECRET.is_match(name) || CLIENT.is_match(name)
}

static USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"([A-Za-z][A-Za-z0-9+.-]*://)[^\s/?#'"<>]*@"#).unwrap());

static HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)\b((?:proxy-)?authorization\s*[:=]\s*)\S.*$").unwrap());

static ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b([a-z0-9_-]*(?:password|passwd|passphrase|secret|token|api[_-]?key|signature)["']?\s*=\s*)("[^"\n]*"|'[^'\n]*'|[^\s"'&;,<>]+)"#,
    )
    .unwrap()
});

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
        let text = USERINFO.replace_all(&text, format!("${{1}}{HIDDEN}@"));
        let text = HEADER.replace_all(&text, format!("${{1}}{HIDDEN}"));
        let text = ASSIGNED.replace_all(&text, |found: &Captures| {
            // `token = shift` is code, and not a value, but nobody misses that.
            format!("{}{HIDDEN}", &found[1])
        });
        text.into_owned()
    }

    /// The part of the `environment` that belongs into a report.
    pub fn environment(&self, environment: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        environment
            .iter()
            .filter(|(name, _)| WANTED.is_match(name) && !is_private(name))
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
            ("Foo::Token is up to date.", "Foo::Token is up to date."),
        ] {
            assert_eq!(filter.text(text), expected);
        }
    }

    #[test]
    fn only_what_matters_of_the_environment_is_kept() {
        let all = environment(&[
            ("PERL5LIB", "/lib"),
            ("PERL_CPANM_OPT", "--mirror https://private.example/"),
            ("PERL_CARTON_MIRROR", "https://private.example/"),
            ("PERL_MM_OPT", "X=https://me:pw@host/"),
            ("PERL_API_TOKEN", "abc123xyz"),
            ("AUTOMATED_TESTING", "1"),
            ("PATH", "/bin:/abc123xyz"),
            ("LC_ALL", "C"),
            ("AWS_PROFILE", "work"),
            ("HOME", "/home/me"),
        ]);
        let kept = Filter::new(&all).environment(&all);
        let expected = environment(&[
            ("PERL5LIB", "/lib"),
            ("PERL_MM_OPT", "X=https://***@host/"),
            ("AUTOMATED_TESTING", "1"),
            ("PATH", "/bin:/***"),
            ("LC_ALL", "C"),
        ]);
        assert_eq!(kept, expected);
    }
}
