//! X.509 facts from the certificate material inside a Secret.
//!
//! A TLS Secret holds PEM: a leaf certificate, often a chain. The useful part
//! for an operator is not the base64 blob but who the certificate is for, who
//! signed it, and whether it is inside its validity window — that is what this
//! module extracts. It deliberately does not verify the signature chain: trust
//! is the cluster's decision, and pretending to re-derive it here would be a
//! different promise.

use x509_parser::pem::Pem;
use x509_parser::prelude::*;

/// The parts of a certificate a detail view can show without being a PKI tool.
#[derive(Clone, Debug, PartialEq)]
pub struct CertificateInfo {
    /// Subject, in the directory-string form the certificate stores.
    pub subject: String,
    /// Issuer, same form.
    pub issuer: String,
    /// DNS names, URIs, e-mail addresses and IP addresses from the SAN
    /// extension, in the order the certificate lists them.
    pub san: Vec<String>,
    pub not_before: i64,
    pub not_after: i64,
    /// The parser's printable form of the two dates; UTC, as encoded.
    pub not_before_text: String,
    pub not_after_text: String,
    pub serial: String,
    pub is_ca: bool,
}

/// Where a certificate sits relative to a given moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Validity {
    Valid,
    Expired,
    NotYetValid,
}

impl Validity {
    pub fn label(self) -> &'static str {
        match self {
            Validity::Valid => "valid",
            Validity::Expired => "expired",
            Validity::NotYetValid => "not yet valid",
        }
    }
}

/// Parse every certificate in a PEM blob. Non-certificate blocks (a private
/// key, a chain comment) are skipped; unparseable blocks are skipped too, so a
/// malformed second certificate does not hide a good first one.
pub fn parse_pem_certificates(pem: &str) -> Vec<CertificateInfo> {
    let mut out = Vec::new();
    for block in Pem::iter_from_buffer(pem.as_bytes()) {
        let Ok(block) = block else {
            continue;
        };
        let Ok(certificate) = block.parse_x509() else {
            continue;
        };
        let validity = certificate.validity();
        out.push(CertificateInfo {
            subject: certificate.subject().to_string(),
            issuer: certificate.issuer().to_string(),
            san: subject_alt_names(&certificate),
            not_before: validity.not_before.timestamp(),
            not_after: validity.not_after.timestamp(),
            not_before_text: validity.not_before.to_string(),
            not_after_text: validity.not_after.to_string(),
            serial: hex(certificate.raw_serial()),
            is_ca: certificate.is_ca(),
        });
    }
    out
}

/// The SAN extension is optional and may be malformed; both cases mean "no
/// names to show", not "the certificate is invalid".
fn subject_alt_names(certificate: &X509Certificate<'_>) -> Vec<String> {
    let Ok(Some(extension)) = certificate.subject_alternative_name() else {
        return Vec::new();
    };
    extension
        .value
        .general_names
        .iter()
        .filter_map(|name| match name {
            GeneralName::DNSName(name) => Some((*name).to_string()),
            GeneralName::RFC822Name(name) => Some((*name).to_string()),
            GeneralName::URI(uri) => Some((*uri).to_string()),
            GeneralName::IPAddress(bytes) => Some(ip_text(bytes)),
            _ => None,
        })
        .collect()
}

fn ip_text(bytes: &[u8]) -> String {
    match bytes.len() {
        4 => format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]),
        16 => {
            let groups: Vec<String> = bytes
                .chunks(2)
                .map(|pair| format!("{:x}", u16::from_be_bytes([pair[0], pair[1]])))
                .collect();
            groups.join(":")
        }
        _ => hex(bytes),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn validity_at(certificate: &CertificateInfo, now: i64) -> Validity {
    if now < certificate.not_before {
        Validity::NotYetValid
    } else if now > certificate.not_after {
        Validity::Expired
    } else {
        Validity::Valid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAF: &str = include_str!("../tests/fixtures/leaf.pem");

    #[test]
    fn a_pem_certificate_yields_subject_names_and_a_window() {
        let certificates = parse_pem_certificates(LEAF);
        assert_eq!(certificates.len(), 1);
        let certificate = &certificates[0];
        assert!(certificate.subject.contains("ledger.payments.svc"));
        assert!(certificate.issuer.contains("ledger.payments.svc"));
        assert_eq!(
            certificate.san,
            vec![
                "ledger.payments.svc".to_string(),
                "*.payments.svc".to_string(),
                "10.0.0.7".to_string()
            ]
        );
        assert!(certificate.not_before > 0);
        assert!(certificate.not_after > certificate.not_before);
        assert!(!certificate.is_ca);
        assert!(!certificate.serial.is_empty());
    }

    #[test]
    fn validity_is_classified_against_an_explicit_moment() {
        let certificate = &parse_pem_certificates(LEAF)[0];
        assert_eq!(
            validity_at(certificate, certificate.not_before - 1),
            Validity::NotYetValid
        );
        assert_eq!(
            validity_at(certificate, certificate.not_before + 1),
            Validity::Valid
        );
        assert_eq!(
            validity_at(certificate, certificate.not_after + 1),
            Validity::Expired
        );
    }

    #[test]
    fn a_blob_without_certificates_is_empty_not_an_error() {
        assert!(parse_pem_certificates("not a certificate").is_empty());
        assert!(parse_pem_certificates("").is_empty());
    }
}
