//! The TLS roots FerrisRBE's HTTP and gRPC clients trust.
//!
//! Mozilla's root set (`webpki-root-certs`) without the roots Bazel 8.8.2
//! removed from its JDK after the compromise of an eMudhra intermediate CA
//! key, plus the eMudhra roots Mozilla itself already dropped, so a lockfile
//! that resolves an older `webpki-root-certs` cannot bring them back.

use base64::Engine;
use sha2::{Digest, Sha256};

/// SHA-256 of the DER of every root left out, as lowercase hex.
pub const DISTRUSTED_ROOTS: [(&str, &str); 6] = [
    (
        "emSign Root CA - G1",
        "40f6af0346a99aa1cd1d555a4e9cce62c7f9634603ee406615833dc8c8d00367",
    ),
    (
        "emSign Root CA - G2",
        "1aa0c2709e831bd6e3b5129a00ba41f7eeef020872f1e6504bf0f6c3f24f3af3",
    ),
    (
        "emSign ECC Root CA - G3",
        "86a1ecba089c4a8d3bbe2734c612ba341d813e043cf9e8a862cd5c57a36bbe6b",
    ),
    (
        "emSign Root CA - C1",
        "125609aa301da0a249b97a8239cb6a34216f44dcac9f3954b14292f2e8c8608f",
    ),
    (
        "emSign ECC Root CA - C3",
        "bc4d809b15189d78db3e1d8cf4f9726a795da1643ca5f1358e1ddb0edc0d7eb3",
    ),
    (
        "AAA Certificate Services",
        "d7a7a0fb5d7e2731d771e9484ebcdef71d5f0c3e0a2948782bc83ee0ea699ef4",
    ),
];

fn is_distrusted(der: &[u8]) -> bool {
    let fingerprint = hex::encode(Sha256::digest(der));
    DISTRUSTED_ROOTS
        .iter()
        .any(|(_, distrusted)| *distrusted == fingerprint)
}

/// DER of every trusted root.
pub fn trusted_root_certs() -> impl Iterator<Item = &'static [u8]> {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| cert.as_ref())
        .filter(|der| !is_distrusted(der))
}

/// PEM of every trusted root, for clients such as tonic that take no DER.
pub fn trusted_root_pems() -> impl Iterator<Item = String> {
    trusted_root_certs().map(|der| {
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
            .collect();
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            lines.join("\n")
        )
    })
}

/// A reqwest client builder that trusts exactly [`trusted_root_certs`],
/// instead of the roots built into reqwest.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    trusted_root_certs()
        .filter_map(|der| reqwest::Certificate::from_der(der).ok())
        .fold(
            reqwest::Client::builder().tls_built_in_root_certs(false),
            |builder, root| builder.add_root_certificate(root),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_trusted_root_is_distrusted() {
        assert!(trusted_root_certs().all(|der| !is_distrusted(der)));
    }

    #[test]
    fn only_the_distrusted_roots_are_left_out() {
        let all = webpki_root_certs::TLS_SERVER_ROOT_CERTS.len();
        let present = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter(|cert| is_distrusted(cert.as_ref()))
            .count();
        assert_eq!(trusted_root_certs().count(), all - present);
        assert!(all - present > 100, "{} roots left", all - present);
    }

    #[test]
    fn every_trusted_root_parses_for_reqwest() {
        for der in trusted_root_certs() {
            reqwest::Certificate::from_der(der).expect("root parses");
        }
        http_client_builder().build().expect("client builds");
    }

    #[test]
    fn pems_round_trip_to_the_same_der() {
        for (pem, der) in trusted_root_pems().zip(trusted_root_certs()) {
            let body: String = pem
                .lines()
                .filter(|line| !line.starts_with("-----"))
                .collect();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(body)
                .expect("base64");
            assert_eq!(decoded, der);
        }
    }
}
