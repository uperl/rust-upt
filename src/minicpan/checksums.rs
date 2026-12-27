//! The `CHECKSUMS` that PAUSE keeps in each directory with archives, as
//! `cpanm --verify` needs them.
//!
//! They are Perl code, that assigns a hash, and are normally signed. The mirror has them
//! as they are upstream, whatever else is in them. This looks into them only as far as it
//! takes to tell whether one is complete, and which archives it is good for. Nothing here
//! verifies a signature.

use std::collections::HashMap;

use anyhow::{Result, bail};

/// What the files are called.
pub(super) const NAME: &str = "CHECKSUMS";

/// The path of the one for the `archive`, both under `authors/id/`.
pub(super) fn path_for(archive: &str) -> String {
    match archive.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{NAME}"),
        None => NAME.to_string(),
    }
}

/// Fail if `bytes` are not those of such a file, or are recognizably not all of them.
pub(super) fn check(bytes: &[u8]) -> Result<()> {
    let text = String::from_utf8_lossy(bytes);
    let assigned = text
        .lines()
        .any(|line| line.trim_start().starts_with("$cksum") && line.contains('='));
    if !assigned {
        bail!("this is not a {NAME} file");
    }
    let end = if text.contains("-----BEGIN PGP SIGNED MESSAGE-----") {
        text.contains("-----END PGP SIGNATURE-----")
    } else {
        // There can be a comment, or `1;`, after it.
        text.lines()
            .any(|line| matches!(line.trim_end(), "}" | "};"))
    };
    if !end {
        bail!("the {NAME} file is incomplete");
    }
    Ok(())
}

/// The SHA-256 of each file that `bytes` have one for, by its name. This knows the layout
/// that `CPAN::Checksums` gives them, which has each on a line of its own.
pub(super) fn digests(bytes: &[u8]) -> HashMap<String, String> {
    let text = String::from_utf8_lossy(bytes);
    let mut found = HashMap::new();
    let mut name = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once("=>") else {
            continue;
        };
        let (key, value) = (unquote(key), value.trim().trim_end_matches(','));
        if value == "{" {
            name = Some(key);
        } else if key == "sha256"
            && let Some(name) = name
        {
            found.insert(name.to_string(), unquote(value).to_ascii_lowercase());
        }
    }
    found
}

fn unquote(text: &str) -> &str {
    text.trim().trim_matches(['\'', '"'])
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSIGNED: &str = "# CHECKSUMS file written by hand\n$cksum = {\n  \
        'One-1.00.tar.gz' => {\n    'md5' => 'aa',\n    'sha256' => 'AB12',\n    \
        'sha256-ungz' => 'ff',\n    'size' => 3\n  },\n  \
        'sub' => {\n    'isdir' => 1\n  },\n  \
        \"Two-1.00.tgz\" => {\n    \"sha256\" => \"cd34\"\n  }\n};\n";

    fn signed(text: &str) -> String {
        format!(
            "0&&<<''; # this PGP-signed message is also valid perl\n\
             -----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\n{text}__END__\n\
             -----BEGIN PGP SIGNATURE-----\n\nxxxx\n-----END PGP SIGNATURE-----\n"
        )
    }

    #[test]
    fn each_directory_has_its_own() {
        assert_eq!(path_for("A/AC/ACME/x/One-1.zip"), "A/AC/ACME/x/CHECKSUMS");
        assert_eq!(path_for("One-1.zip"), "CHECKSUMS");
    }

    #[test]
    fn digests_are_found_whether_signed_or_not() {
        for text in [UNSIGNED.to_string(), signed(UNSIGNED)] {
            for text in [text.replace('\n', "\r\n"), text] {
                check(text.as_bytes()).unwrap();
                let found = digests(text.as_bytes());
                assert_eq!(found.len(), 2);
                assert_eq!(found["One-1.00.tar.gz"], "ab12");
                assert_eq!(found["Two-1.00.tgz"], "cd34");
            }
        }
    }

    #[test]
    fn others_and_incomplete_ones_are_recognized() {
        let signed = signed(UNSIGNED);
        for bad in [
            "",
            "<html><body>Sorry</body></html>",
            &UNSIGNED[..UNSIGNED.len() - 4],
            &signed[..signed.len() - 10],
            &signed[..signed.len() / 2],
        ] {
            assert!(check(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}
