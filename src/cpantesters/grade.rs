//! Grades for reports, following the conventions of `CPAN::Reporter`.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// The grades there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Grade {
    /// The tests passed.
    Pass,
    /// The tests failed.
    Fail,
    /// It is not for this perl or platform.
    Na,
    /// It could not be tested, or it has no tests.
    Unknown,
}

impl std::fmt::Display for Grade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Grade::Pass => "PASS",
            Grade::Fail => "FAIL",
            Grade::Na => "NA",
            Grade::Unknown => "UNKNOWN",
        })
    }
}

/// How a step went, and what matters for what that means.
#[derive(Debug, Clone, Default)]
pub struct Step<'a> {
    /// `configure`, `build` or `test`.
    pub step: &'a str,
    pub output: &'a str,
    pub success: bool,
    /// It was ended by a signal, such as that of Ctrl-C.
    pub interrupted: bool,
    /// Whether configuring left something to build with.
    pub is_configured: bool,
    /// It needs another version of perl.
    pub needs_other_perl: bool,
    /// Something that it needs for this is not there.
    pub is_incomplete: bool,
    /// There is a `test.pl`, which runs without a test harness.
    pub has_test_script: bool,
}

/// What to make of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Go on, to know more.
    Continue,
    Report(Grade),
    /// This says nothing about the distribution, for the reason given.
    Discard(&'static str),
}

macro_rules! regex {
    ($name:ident, $regex:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($regex).unwrap());
    };
}

regex!(
    WRONG_PERL,
    r"(?im)Perl .*? required.*?--this is only|Perl version .*? or higher required\. We run|ERROR: perl: Version .*? is installed, but we need version|ERROR: perl \(.*?\) is installed, but we need version|Error evaling version line 'BEGIN|Could not eval '"
);
regex!(UNSUPPORTED, r"(?i)No support for OS|OS unsupported");
regex!(
    NO_HARNESS,
    r"open3: IO::Pipe: Can't spawn.*?TAP/Parser/Iterator/Process\.pm"
);
regex!(
    NO_TARGET,
    r"(?i)No rule to make target .?test\b|don't know how to make test\b"
);
// How `make` runs one, which can also be that of a distribution in a subdirectory.
regex!(TEST_SCRIPT, r"(?m)blib\b.*\btest\.pl\s*$");
regex!(
    SUMMARY,
    r"(?m)^(?:Result:\s+(?<result>[A-Z]+)|(?<pass>All tests successful)|(?<none>.?No tests defined|FAILED--no tests were run|FAILED--.*--no output)|(?<fail>Failed \d+/\d+ test|.*FAILED--Further testing stopped|.*Bailout called\.\s+Further testing stopped))"
);

/// Whether one of the messages about a wrong version of perl is in `output`. It can also
/// be why a test was skipped.
fn is_wrong_perl(output: &str) -> bool {
    WRONG_PERL
        .find_iter(output)
        .any(|found| !output[..found.start()].ends_with("skipped: "))
}

/// The grade that the summaries of test harnesses in `output` stand for: that of the last one
/// that had tests. There can be several, since `make` also tests the distributions in
/// subdirectories, and only some of these may have any.
fn summary(output: &str) -> Option<Grade> {
    let grades = SUMMARY.captures_iter(output).map(|found| {
        if let Some(result) = found.name("result") {
            return match result.as_str() {
                "PASS" => Grade::Pass,
                "NOTESTS" => Grade::Unknown,
                _ => Grade::Fail,
            };
        }
        match (found.name("pass"), found.name("none")) {
            (Some(_), _) => Grade::Pass,
            (_, Some(_)) => Grade::Unknown,
            _ => Grade::Fail,
        }
    });
    grades.reduce(|last, grade| match grade {
        Grade::Unknown => last,
        _ => grade,
    })
}

/// What `step` means for a report. A grade other than `UNKNOWN` or `NA` takes tests.
pub fn verdict(step: &Step) -> Verdict {
    let is_test = step.step == "test";
    // Only the exit status tells about that.
    let has_script = step.has_test_script || TEST_SCRIPT.is_match(step.output);
    if step.success {
        if !is_test {
            // The way to say so is to stop without an error, and without a `Makefile`.
            if step.step == "configure" && !step.is_configured {
                if is_wrong_perl(step.output) || UNSUPPORTED.is_match(step.output) {
                    return Verdict::Report(Grade::Na);
                }
                return Verdict::Discard("configuring it left nothing to build it with");
            }
            return Verdict::Continue;
        }
        if has_script {
            return Verdict::Report(Grade::Pass);
        }
        match summary(step.output) {
            Some(Grade::Fail) => {}
            Some(grade) => return Verdict::Report(grade),
            None if UNSUPPORTED.is_match(step.output) => return Verdict::Report(Grade::Na),
            None => return Verdict::Report(Grade::Pass),
        }
    }
    if step.interrupted {
        Verdict::Discard("it was interrupted")
    } else if is_test && NO_HARNESS.is_match(step.output) {
        Verdict::Discard("the test harness failed")
    } else if step.needs_other_perl
        || is_wrong_perl(step.output)
        || UNSUPPORTED.is_match(step.output)
    {
        Verdict::Report(Grade::Na)
    } else if is_test && NO_TARGET.is_match(step.output) {
        Verdict::Report(Grade::Unknown)
    } else if step.is_incomplete {
        Verdict::Discard("prerequisites are missing")
    } else if is_test && (has_script || summary(step.output) != Some(Grade::Unknown)) {
        Verdict::Report(Grade::Fail)
    } else {
        Verdict::Report(Grade::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step<'a>(step: &'a str, success: bool, output: &'a str) -> Step<'a> {
        Step {
            step,
            output,
            success,
            is_configured: true,
            ..Step::default()
        }
    }

    #[test]
    fn grades_follow_the_conventions() {
        use Grade::{Fail, Na, Pass, Unknown};
        for (name, success, output, grade) in [
            ("configure", false, "Oops", Unknown),
            ("configure", false, "OS unsupported\n", Na),
            ("configure", false, "No support for OS at x", Na),
            (
                "configure",
                false,
                "Perl v5.99.0 required--this is only v5.40.0, stopped",
                Na,
            ),
            (
                "configure",
                false,
                "Perl version 5.99 or higher required. We run 5.40.",
                Na,
            ),
            ("build", false, "cc: error", Unknown),
            ("test", true, "All tests successful.\nResult: PASS\n", Pass),
            ("test", true, "All tests successful.\n", Pass),
            // One with its own way to test.
            ("test", true, "fine\n", Pass),
            (
                "test",
                false,
                "Result: FAIL\nFailed 1/2 test programs.",
                Fail,
            ),
            ("test", false, "Oops", Fail),
            // Whatever it says, that is no success.
            ("test", false, "Result: PASS\n", Fail),
            ("test", true, "Result: FAIL\n", Fail),
            ("test", true, "Result: NOTESTS\n", Unknown),
            (
                "test",
                true,
                "No tests defined for Foo extension.\n",
                Unknown,
            ),
            ("test", false, "FAILED--Further testing stopped: x\n", Fail),
            (
                "test",
                false,
                "make: *** No rule to make target 'test'.  Stop.\n",
                Unknown,
            ),
            ("test", false, "OS unsupported\nResult: FAIL\n", Na),
            // What a test says does not count if they passed.
            ("test", true, "OS unsupported\nResult: PASS\n", Pass),
            ("test", true, "Result: FAIL\nResult: PASS\n", Pass),
            (
                "test",
                false,
                "a.t .. skipped: Perl 5.99 required--this is only 5.40\nResult: FAIL\n",
                Fail,
            ),
        ] {
            let found = verdict(&step(name, success, output));
            assert_eq!(found, Verdict::Report(grade), "{name} {success} {output:?}");
        }
        for name in ["configure", "build"] {
            assert_eq!(verdict(&step(name, true, "")), Verdict::Continue);
        }
    }

    #[test]
    fn what_says_nothing_about_a_distribution_is_discarded() {
        let is_discarded = |step: &Step| matches!(verdict(step), Verdict::Discard(_));
        for name in ["configure", "build", "test"] {
            let failed = step(name, false, "Oops");
            assert!(is_discarded(&Step {
                interrupted: true,
                ..failed.clone()
            }));
            let incomplete = Step {
                is_incomplete: true,
                ..failed
            };
            assert!(is_discarded(&incomplete));
            // That is why it is not there.
            let other = Step {
                needs_other_perl: true,
                ..incomplete
            };
            assert_eq!(verdict(&other), Verdict::Report(Grade::Na));
        }
        let left_nothing = |output| Step {
            is_configured: false,
            ..step("configure", true, output)
        };
        assert!(is_discarded(&left_nothing("Bye")));
        let verdict = verdict(&left_nothing("OS unsupported"));
        assert_eq!(verdict, Verdict::Report(Grade::Na));
    }

    #[test]
    fn having_no_tests_only_counts_if_there_are_none_at_all() {
        use Grade::{Fail, Pass, Unknown};
        const NONE: &str = "No tests defined for Foo extension.\n";
        const OK: &str = "All tests successful.\nResult: PASS\n";
        const NOT_OK: &str = "Result: FAIL\nFailed 1/1 test programs. 1/1 subtests failed.\n";
        const SCRIPT: &str =
            "PERL_DL_NONLAZY=1 \"/usr/bin/perl\" \"-Iblib/lib\" \"-Iblib/arch\" test.pl\n";
        for (success, output, grade) in [
            (true, [NONE, NONE], Unknown),
            (true, [NONE, OK], Pass),
            (true, [OK, NONE], Pass),
            (true, [NONE, SCRIPT], Pass),
            (true, [SCRIPT, NONE], Pass),
            (false, [NONE, NONE], Unknown),
            (false, [NOT_OK, NONE], Fail),
            (false, [OK, NOT_OK], Fail),
            (false, [SCRIPT, NONE], Fail),
            // It is only mentioned.
            (true, ["cp test.pl blib\n", NONE], Unknown),
        ] {
            let output = output.concat();
            let found = verdict(&step("test", success, &output));
            assert_eq!(found, Verdict::Report(grade), "{success} {output}");
        }
        // Even if `make` does not show that it runs it.
        for (success, grade) in [(true, Pass), (false, Fail)] {
            let script = Step {
                has_test_script: true,
                ..step("test", success, NONE)
            };
            assert_eq!(verdict(&script), Verdict::Report(grade));
        }
    }
}
