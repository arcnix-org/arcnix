//! URL and bookmark validation shared by the desktop browser and settings.
use std::net::Ipv6Addr;

use anyhow::{Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::model::ServerProfile;

pub const URL_LIMIT: usize = 4096;
pub const DATA_URL_LIMIT: usize = 16 * 1024 * 1024;
pub const BOOKMARK_LIMIT: usize = 32;
pub(crate) const BOOKMARK_TITLE_LIMIT: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
}

pub fn parse_address(value: &str) -> Result<Url> {
    ensure!(
        value.len() <= URL_LIMIT && !value.chars().any(char::is_control),
        "Invalid web address"
    );
    let url = Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none(),
        "Enter an HTTP or HTTPS address",
    );
    Ok(url)
}

/// Permit HTTP(S) attachments, page-created blobs on HTTP(S) origins, and bounded data URLs.
pub fn downloadable_address(value: &str) -> bool {
    if let Some(rest) = value.strip_prefix("blob:") {
        parse_address(rest).is_ok()
    } else if value.starts_with("data:") {
        value.len() <= DATA_URL_LIMIT && !value.chars().any(char::is_control)
    } else {
        parse_address(value).is_ok()
    }
}

/// An explicit scheme is binding. For bare addresses the browser can try HTTP
/// after a transport failure on the initial HTTPS navigation.
pub fn address_candidates(address: &str) -> Result<(String, Option<String>)> {
    let address = address.trim();
    if address
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains(['/', '?', '#']))
    {
        return Ok((parse_address(address)?.into(), None));
    }
    let host = address.split(['/', '?', '#']).next().unwrap_or_default();
    ensure!(
        !host.is_empty() && !address.contains('\\'),
        "Invalid web address"
    );
    let authority = if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]{}", &address[host.len()..])
    } else {
        address.to_owned()
    };
    Ok((
        parse_address(&format!("https://{authority}"))?.into(),
        Some(parse_address(&format!("http://{authority}"))?.into()),
    ))
}

pub(crate) fn validate_bookmarks(bookmarks: &[Bookmark]) -> Result<()> {
    ensure!(
        bookmarks.len() <= BOOKMARK_LIMIT,
        "Too many browser bookmarks"
    );
    for bookmark in bookmarks {
        ensure!(
            !bookmark.title.is_empty()
                && bookmark.title.len() <= BOOKMARK_TITLE_LIMIT
                && !bookmark.title.chars().any(char::is_control),
            "Invalid bookmark title"
        );
        parse_address(&bookmark.url)?;
    }
    Ok(())
}

pub fn profile_key(profile: &ServerProfile, fingerprint: &str) -> String {
    let mut key = Sha256::new();
    for value in [&profile.host, &profile.username, &profile.id, fingerprint] {
        key.update(value.len().to_le_bytes());
        key.update(value);
    }
    key.update(profile.port.to_le_bytes());
    format!("{:x}", key.finalize())
}

/// A certificate the browser refused, offered for "Continue anyway".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateProblem {
    /// The host the page was loaded from, as the engine keys exceptions.
    pub host: String,
    /// SHA-256 of the DER certificate, as colon-separated uppercase hex.
    pub fingerprint: String,
    /// Subject and issuer names, when the engine reports them.
    pub subject: String,
    pub issuer: String,
}

/// A host and certificate the user chose to trust for this run.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CertificateException {
    pub host: String,
    pub fingerprint: String,
}

impl CertificateProblem {
    /// Describe the leaf certificate `der` served for `url`. `None` unless
    /// the address is HTTPS with a host. Any length is accepted: a refused
    /// page may be a long redirect.
    pub fn new(url: &str, der: &[u8], subject: &str, issuer: &str) -> Option<Self> {
        let address = Url::parse(url).ok()?;
        if address.scheme() != "https" || der.is_empty() {
            return None;
        }
        let host = address
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']');
        let short = |value: &str| -> String {
            value
                .chars()
                // Control and bidi formatting characters could make a name
                // read as something else.
                .filter(|c| {
                    !c.is_control()
                        && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                .take(512)
                .collect()
        };
        Some(Self {
            host: host.to_ascii_lowercase(),
            fingerprint: fingerprint(der),
            subject: short(subject),
            issuer: short(issuer),
        })
    }

    pub fn exception(&self) -> CertificateException {
        CertificateException {
            host: self.host.clone(),
            fingerprint: self.fingerprint.clone(),
        }
    }
}

/// SHA-256 of a DER certificate, as browsers show it: `AB:CD:…`.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The first certificate in PEM text, as DER.
pub fn pem_der(pem: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let body = pem
        .split("-----BEGIN CERTIFICATE-----")
        .nth(1)?
        .split("-----END CERTIFICATE-----")
        .next()?;
    let text: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()
        .filter(|der| !der.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_preserve_explicit_schemes_ports_and_paths() -> Result<()> {
        for host in ["192.168.5.87", "localhost", "[::1]", "example.com"] {
            let (tls, plain) = address_candidates(&format!("{host}/status?q=1#top"))?;
            assert_eq!(tls, format!("https://{host}/status?q=1#top"));
            assert_eq!(plain.unwrap(), format!("http://{host}/status?q=1#top"));
        }
        assert_eq!(address_candidates("::1")?.0, "https://[::1]/");
        assert_eq!(
            address_candidates("host:443")?.1.unwrap(),
            "http://host:443/"
        );
        assert_eq!(address_candidates("host:80")?.0, "https://host:80/");
        for url in ["http://host/", "https://host/"] {
            assert_eq!(address_candidates(url)?, (url.to_owned(), None));
        }
        for invalid in [
            "",
            "//host",
            "file:///path",
            "user:pass@host",
            "javascript:alert(1)",
        ] {
            assert!(address_candidates(invalid).is_err());
        }
        for allowed in [
            "https://github.com/openjdk/jdk21u/releases/download/tag/jdk.tar.gz",
            "http://192.168.4.64:8080/export.zip",
            "blob:https://example.com/550e8400-e29b-41d4-a716-446655440000",
            "blob:http://127.0.0.1:3000/id",
            "data:text/csv;base64,aWQsbmFtZQo=",
        ] {
            assert!(downloadable_address(allowed), "{allowed}");
        }
        for denied in [
            "",
            "about:blank",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "blob:null/550e8400",
            "blob:about:blank",
            "https://user:secret@example.com/archive.zip",
            "data:text/plain,bad\ncontrol",
        ] {
            assert!(!downloadable_address(denied), "{denied}");
        }
        Ok(())
    }

    #[test]
    fn certificate_problems_key_by_lowercase_host_and_der_fingerprint() {
        let der = b"fixture certificate";
        let problem = CertificateProblem::new(
            "https://Panel.Example.com:8443/login?next=/",
            der,
            "CN=panel\n",
            "CN=panel",
        )
        .expect("an HTTPS page");
        assert_eq!(problem.host, "panel.example.com");
        assert_eq!(problem.fingerprint, fingerprint(der));
        assert_eq!(problem.fingerprint.len(), 32 * 3 - 1);
        assert_eq!(problem.subject, "CN=panel");
        let ipv6 = CertificateProblem::new("https://[fd00::1]/", der, "", "").expect("IPv6");
        assert_eq!(ipv6.host, "fd00::1");
        assert!(CertificateProblem::new("http://panel/", der, "", "").is_none());
        assert!(CertificateProblem::new("https://panel/", b"", "", "").is_none());
        assert!(CertificateProblem::new("file:///etc/passwd", der, "", "").is_none());
        let long = format!("https://panel/callback?{}", "a".repeat(8000));
        assert_eq!(
            CertificateProblem::new(&long, der, "", "").map(|p| p.host),
            Some("panel".into())
        );
        let spoofed = CertificateProblem::new("https://panel/", der, "CN=\u{202e}moc.lapyap", "")
            .expect("problem");
        assert_eq!(spoofed.subject, "CN=moc.lapyap");
    }

    #[test]
    fn fingerprints_match_the_sha256_of_the_der_bytes() {
        assert_eq!(
            fingerprint(b""),
            "E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
        );
    }

    #[test]
    fn pem_text_decodes_to_the_first_certificate() {
        let pem = "-----BEGIN CERTIFICATE-----\r\nYWJj\r\nZGVm\r\n-----END CERTIFICATE-----\n\
                   -----BEGIN CERTIFICATE-----\neHl6\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_der(pem).as_deref(), Some(&b"abcdef"[..]));
        assert_eq!(pem_der("no certificate"), None);
        assert_eq!(
            pem_der("-----BEGIN CERTIFICATE-----\n!!\n-----END CERTIFICATE-----"),
            None
        );
    }
}
