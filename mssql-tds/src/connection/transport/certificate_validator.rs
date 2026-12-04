// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Certificate validation module for ServerCertificate connection keyword
//!
//! This module implements certificate pinning by performing exact binary matching
//! between a user-provided certificate file and the server's certificate during
//! the SSL/TLS handshake.

use crate::core::TdsResult;
use crate::error::Error;
use native_tls::Certificate;
use std::fs;
use std::path::Path;
use tracing::{debug, info};

/// Load a certificate from a file path and convert to DER format.
/// Supports both DER and PEM encoded X.509 certificates.
/// Uses native-tls Certificate API for automatic format detection and conversion.
///
/// # Arguments
/// * `path` - Path to the certificate file
///
/// # Returns
/// * `Ok(Vec<u8>)` - DER-encoded certificate data
/// * `Err(Error)` - File not found, IO error, or invalid format
pub fn load_certificate_from_file(path: &Path) -> TdsResult<Vec<u8>> {
    debug!("Loading certificate from file: {path:?}");

    // Check if file exists
    if !path.exists() {
        return Err(Error::CertificateNotFound {
            path: path.to_path_buf(),
        });
    }

    // Read certificate file
    let cert_data = fs::read(path).map_err(|e| Error::CertificateFileIoError {
        path: path.to_path_buf(),
        error: e.to_string(),
    })?;

    // Try to parse as PEM first, fall back to DER
    // native-tls handles the format detection and parsing
    let certificate = Certificate::from_pem(&cert_data)
        .or_else(|_| {
            debug!("Not PEM format, trying DER");
            Certificate::from_der(&cert_data)
        })
        .map_err(|_| Error::InvalidCertificateFormat {
            path: path.to_path_buf(),
        })?;

    // Convert to DER format for binary comparison
    let der_data = certificate
        .to_der()
        .map_err(|_| Error::InvalidCertificateFormat {
            path: path.to_path_buf(),
        })?;

    info!(
        "Successfully loaded certificate from: {path:?} ({} bytes)",
        der_data.len()
    );
    Ok(der_data)
}

/// Check if a certificate has expired.
/// Uses the X.509 notAfter field to determine expiry.
///
/// # Arguments
/// * `der_data` - DER-encoded certificate data
///
/// # Returns
/// * `Ok(true)` - Certificate has expired
/// * `Ok(false)` - Certificate is still valid
/// * `Err(Error)` - Unable to parse certificate
pub fn is_certificate_expired(der_data: &[u8]) -> TdsResult<bool> {
    use x509_parser::prelude::*;

    let (_, cert) = X509Certificate::from_der(der_data).map_err(|e| {
        Error::ProtocolError(format!(
            "Failed to parse certificate for expiry check: {}",
            e
        ))
    })?;

    // Get the current time
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| Error::ImplementationError(format!("System time error: {}", e)))?;

    // Get certificate validity period
    let not_after = cert.validity().not_after.timestamp();

    // Check if expired
    Ok(now.as_secs() as i64 > not_after)
}

/// Perform constant-time binary comparison of two byte arrays.
/// This prevents timing attacks during certificate validation.
///
/// # Arguments
/// * `a` - First byte array
/// * `b` - Second byte array
///
/// # Returns
/// * `true` if arrays are identical
/// * `false` if arrays differ in size or content
pub fn constant_time_compare(a: &[u8], b: &[u8]) -> bool {
    // First check sizes (this is not timing-sensitive)
    if a.len() != b.len() {
        return false;
    }

    // Constant-time comparison of contents
    // Use XOR and accumulation to avoid short-circuit evaluation
    let mut result = 0u8;
    for (byte_a, byte_b) in a.iter().zip(b.iter()) {
        result |= byte_a ^ byte_b;
    }

    result == 0
}

/// Validate server certificate against user-provided certificate.
/// Performs expiry check and exact binary match.
///
/// # Arguments
/// * `user_cert_path` - Path to user-provided certificate file
/// * `server_cert_der` - DER-encoded server certificate from TLS handshake
///
/// # Returns
/// * `Ok(())` - Certificates match and server cert is valid
/// * `Err(Error)` - Validation failed
pub fn validate_server_certificate(user_cert_path: &Path, server_cert_der: &[u8]) -> TdsResult<()> {
    info!("Validating server certificate against: {user_cert_path:?}");

    // Step 1: Load user-provided certificate
    let user_cert_der = load_certificate_from_file(user_cert_path)?;

    // Step 2: Check server certificate expiry
    if is_certificate_expired(server_cert_der)? {
        return Err(Error::CertificateExpired);
    }

    // Step 3: Perform exact binary match
    if !constant_time_compare(&user_cert_der, server_cert_der) {
        debug!(
            "Certificate mismatch: user cert size={}, server cert size={}",
            user_cert_der.len(),
            server_cert_der.len()
        );
        return Err(Error::CertificateMismatch);
    }

    info!("Server certificate validation successful");
    Ok(())
}

/// What a server certificate says about itself, for a diagnostic report: who
/// it names and when it is valid. Nothing here is a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CertificateSummary {
    /// The subject's distinguished name.
    pub(crate) subject: String,
    /// The subject's common name, which names the host only when the
    /// certificate has no DNS subject alternative name.
    common_name: Option<String>,
    /// The DNS names of the subject alternative name.
    pub(crate) dns_names: Vec<String>,
    /// The IP addresses of the subject alternative name.
    pub(crate) ip_addresses: Vec<std::net::IpAddr>,
    /// The start of the validity, in seconds since the Unix epoch.
    pub(crate) not_before: i64,
    /// The end of the validity, in seconds since the Unix epoch.
    pub(crate) not_after: i64,
}

impl CertificateSummary {
    /// Reads a DER certificate; `None` when it does not parse.
    pub(crate) fn from_der(der: &[u8]) -> Option<Self> {
        use x509_parser::prelude::*;

        let (_, cert) = X509Certificate::from_der(der).ok()?;
        let mut dns_names = Vec::new();
        let mut ip_addresses = Vec::new();
        if let Ok(Some(san)) = cert.subject_alternative_name() {
            for name in &san.value.general_names {
                match name {
                    GeneralName::DNSName(name) => dns_names.push((*name).to_string()),
                    GeneralName::IPAddress(bytes) => match bytes.len() {
                        4 => {
                            let octets: [u8; 4] = (*bytes).try_into().ok()?;
                            ip_addresses.push(std::net::IpAddr::from(octets));
                        }
                        16 => {
                            let octets: [u8; 16] = (*bytes).try_into().ok()?;
                            ip_addresses.push(std::net::IpAddr::from(octets));
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        let common_name = cert
            .subject()
            .iter_common_name()
            .next()
            .and_then(|name| name.as_str().ok())
            .map(str::to_string);
        Some(Self {
            subject: cert.subject().to_string(),
            common_name,
            dns_names,
            ip_addresses,
            not_before: cert.validity().not_before.timestamp(),
            not_after: cert.validity().not_after.timestamp(),
        })
    }

    /// The subject alternative names, DNS names then IP addresses,
    /// comma-separated.
    pub(crate) fn names_list(&self) -> String {
        use std::fmt::Write;
        let mut list = String::new();
        for name in &self.dns_names {
            if !list.is_empty() {
                list.push_str(", ");
            }
            list.push_str(name);
        }
        for address in &self.ip_addresses {
            if !list.is_empty() {
                list.push_str(", ");
            }
            let _ = write!(list, "{address}");
        }
        list
    }

    /// Whether the certificate names `host`: an IP address by its subject
    /// alternative name; a DNS name by it, a wildcard standing for exactly one
    /// leading label, or by the common name when there is no DNS subject
    /// alternative name (RFC 6125; as OpenSSL does, IP alternative names do not
    /// stop the fallback).
    pub(crate) fn names(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.');
        if let Ok(address) = host.parse::<std::net::IpAddr>() {
            return self.ip_addresses.contains(&address);
        }
        if self.dns_names.is_empty() {
            return self
                .common_name
                .as_deref()
                .is_some_and(|name| dns_name_matches(name, host));
        }
        self.dns_names
            .iter()
            .any(|name| dns_name_matches(name, host))
    }
}

/// Whether a certificate's DNS `pattern` matches `host`, ignoring case. A
/// pattern `*.example.com` matches one label before `example.com`, no more
/// and no fewer.
fn dns_name_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim_end_matches('.');
    match pattern.strip_prefix("*.") {
        Some(rest) => host
            .split_once('.')
            .is_some_and(|(label, tail)| !label.is_empty() && tail.eq_ignore_ascii_case(rest)),
        None => pattern.eq_ignore_ascii_case(host),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A test-only EC certificate: subject `O=Contoso Test, CN=db01.contoso.com`,
    /// valid 2020-01-01 to 2030-01-01, with the subject alternative names
    /// `db01.contoso.com`, `*.wild.example.net` and `10.1.2.3`. Its private key
    /// was discarded.
    pub(crate) const TEST_CERTIFICATE: &[u8] = &[
        0x30, 0x82, 0x01, 0x8e, 0x30, 0x82, 0x01, 0x33, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x02,
        0x12, 0x67, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x30,
        0x32, 0x31, 0x15, 0x30, 0x13, 0x06, 0x03, 0x55, 0x04, 0x0a, 0x0c, 0x0c, 0x43, 0x6f, 0x6e,
        0x74, 0x6f, 0x73, 0x6f, 0x20, 0x54, 0x65, 0x73, 0x74, 0x31, 0x19, 0x30, 0x17, 0x06, 0x03,
        0x55, 0x04, 0x03, 0x0c, 0x10, 0x64, 0x62, 0x30, 0x31, 0x2e, 0x63, 0x6f, 0x6e, 0x74, 0x6f,
        0x73, 0x6f, 0x2e, 0x63, 0x6f, 0x6d, 0x30, 0x1e, 0x17, 0x0d, 0x32, 0x30, 0x30, 0x31, 0x30,
        0x31, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x17, 0x0d, 0x33, 0x30, 0x30, 0x31, 0x30,
        0x31, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x30, 0x32, 0x31, 0x15, 0x30, 0x13, 0x06,
        0x03, 0x55, 0x04, 0x0a, 0x0c, 0x0c, 0x43, 0x6f, 0x6e, 0x74, 0x6f, 0x73, 0x6f, 0x20, 0x54,
        0x65, 0x73, 0x74, 0x31, 0x19, 0x30, 0x17, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x10, 0x64,
        0x62, 0x30, 0x31, 0x2e, 0x63, 0x6f, 0x6e, 0x74, 0x6f, 0x73, 0x6f, 0x2e, 0x63, 0x6f, 0x6d,
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0x8a, 0xde, 0xa9,
        0xc7, 0x29, 0xbd, 0x84, 0xf0, 0xba, 0x9f, 0xd7, 0x47, 0x17, 0x8d, 0x62, 0x75, 0x5f, 0xbf,
        0xcb, 0x79, 0xb5, 0xd2, 0xaf, 0x08, 0x81, 0x17, 0xb8, 0x3e, 0xc5, 0x9f, 0x04, 0x53, 0xdf,
        0x6f, 0xee, 0x9c, 0x5e, 0xda, 0x94, 0xc3, 0x80, 0x76, 0x31, 0x1d, 0x55, 0x24, 0xdd, 0x3d,
        0x44, 0x9d, 0x1d, 0x40, 0xef, 0x3c, 0xb2, 0xeb, 0x09, 0xa6, 0x59, 0xe7, 0x0c, 0x60, 0x64,
        0x20, 0xa3, 0x39, 0x30, 0x37, 0x30, 0x35, 0x06, 0x03, 0x55, 0x1d, 0x11, 0x04, 0x2e, 0x30,
        0x2c, 0x82, 0x10, 0x64, 0x62, 0x30, 0x31, 0x2e, 0x63, 0x6f, 0x6e, 0x74, 0x6f, 0x73, 0x6f,
        0x2e, 0x63, 0x6f, 0x6d, 0x82, 0x12, 0x2a, 0x2e, 0x77, 0x69, 0x6c, 0x64, 0x2e, 0x65, 0x78,
        0x61, 0x6d, 0x70, 0x6c, 0x65, 0x2e, 0x6e, 0x65, 0x74, 0x87, 0x04, 0x0a, 0x01, 0x02, 0x03,
        0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x49, 0x00,
        0x30, 0x46, 0x02, 0x21, 0x00, 0x90, 0x19, 0xb1, 0xd5, 0xfe, 0xaf, 0x0c, 0x54, 0x76, 0xf3,
        0x64, 0x71, 0xc9, 0x43, 0x9d, 0xb5, 0xcd, 0x64, 0x9f, 0x5a, 0x5e, 0x71, 0x2b, 0x96, 0x80,
        0xc0, 0x22, 0xf6, 0x5e, 0x13, 0x39, 0x8c, 0x02, 0x21, 0x00, 0xaf, 0xf1, 0x86, 0xda, 0xaa,
        0xc3, 0xb7, 0xa8, 0xb8, 0x43, 0xfa, 0xf2, 0x88, 0x72, 0xe0, 0x2d, 0x72, 0xcf, 0xce, 0xa8,
        0x25, 0x54, 0x7b, 0x8e, 0x79, 0x8b, 0x41, 0xbe, 0xdd, 0x43, 0x93, 0x58,
    ];

    #[test]
    fn a_certificate_is_summarized_with_its_names_and_validity() {
        let summary = CertificateSummary::from_der(TEST_CERTIFICATE).unwrap();
        assert!(
            summary.subject.contains("CN=db01.contoso.com"),
            "{summary:?}"
        );
        assert!(summary.subject.contains("O=Contoso Test"), "{summary:?}");
        assert_eq!(
            summary.dns_names,
            ["db01.contoso.com", "*.wild.example.net"]
        );
        assert_eq!(
            summary.ip_addresses,
            ["10.1.2.3".parse::<std::net::IpAddr>().unwrap()]
        );
        // 2020-01-01T00:00:00Z and 2030-01-01T00:00:00Z.
        assert_eq!(summary.not_before, 1_577_836_800);
        assert_eq!(summary.not_after, 1_893_456_000);
        assert!(CertificateSummary::from_der(b"not a certificate").is_none());
    }

    #[test]
    fn a_certificate_names_its_hosts_by_san_wildcard_and_address() {
        let summary = CertificateSummary::from_der(TEST_CERTIFICATE).unwrap();
        for named in [
            "db01.contoso.com",
            "DB01.Contoso.COM",
            "db01.contoso.com.",
            "a.wild.example.net",
            "10.1.2.3",
        ] {
            assert!(summary.names(named), "{named}");
        }
        for other in [
            "db02.contoso.com",
            "contoso.com",
            "wild.example.net",
            "a.b.wild.example.net",
            "10.1.2.4",
            "",
        ] {
            assert!(!summary.names(other), "{other}");
        }
    }

    /// Without a DNS subject alternative name the common name names the host
    /// (IP alternative names do not count); with one it does not (RFC 6125).
    #[test]
    fn the_common_name_names_a_host_only_without_a_dns_san() {
        let mut summary = CertificateSummary::from_der(TEST_CERTIFICATE).unwrap();
        summary.dns_names.clear();
        summary.ip_addresses.clear();
        assert!(summary.names("db01.contoso.com"));
        assert!(!summary.names("db02.contoso.com"));
        summary.dns_names.push("other.contoso.com".to_string());
        assert!(!summary.names("db01.contoso.com"));

        // Only IP alternative names: a DNS host still falls back to the common
        // name, as OpenSSL does, and a literal IP host is matched by them alone.
        summary.dns_names.clear();
        summary.ip_addresses.push("10.1.2.3".parse().unwrap());
        assert!(summary.names("db01.contoso.com"));
        assert!(!summary.names("db02.contoso.com"));
        assert!(summary.names("10.1.2.3"));
        assert!(!summary.names("10.1.2.4"));
    }

    #[test]
    fn test_constant_time_compare_equal() {
        let a = vec![1, 2, 3, 4, 5];
        let b = vec![1, 2, 3, 4, 5];
        assert!(constant_time_compare(&a, &b));
    }

    #[test]
    fn test_constant_time_compare_different() {
        let a = vec![1, 2, 3, 4, 5];
        let b = vec![1, 2, 3, 4, 6];
        assert!(!constant_time_compare(&a, &b));
    }

    #[test]
    fn test_constant_time_compare_different_sizes() {
        let a = vec![1, 2, 3];
        let b = vec![1, 2, 3, 4];
        assert!(!constant_time_compare(&a, &b));
    }

    #[test]
    fn test_load_certificate_file_not_found() {
        let p = Path::new("/nonexistent/path/cert.cer");
        let result = load_certificate_from_file(p);
        assert!(result.is_err());
        match result {
            Err(Error::CertificateNotFound { path }) => {
                assert_eq!(path, p);
            }
            _ => panic!("Expected CertificateNotFound error"),
        }
    }

    #[test]
    fn test_load_certificate_from_pem() {
        // Path relative to the crate root
        let cert_path = Path::new("tests/test_certificates/valid_cert.pem");
        let result = load_certificate_from_file(cert_path);

        match result {
            Ok(der_bytes) => {
                // Verify we got a DER-encoded certificate
                assert!(!der_bytes.is_empty(), "DER bytes should not be empty");
                // DER certificates typically start with 0x30 (SEQUENCE tag)
                assert_eq!(
                    der_bytes[0], 0x30,
                    "DER certificate should start with SEQUENCE tag"
                );
            }
            Err(e) => panic!("Failed to load PEM certificate: {:?}", e),
        }
    }

    #[test]
    fn test_load_certificate_from_der() {
        // Path relative to the crate root
        let cert_path = Path::new("tests/test_certificates/valid_cert.der");
        let result = load_certificate_from_file(cert_path);

        match result {
            Ok(der_bytes) => {
                // Verify we got a DER-encoded certificate
                assert!(!der_bytes.is_empty(), "DER bytes should not be empty");
                // DER certificates typically start with 0x30 (SEQUENCE tag)
                assert_eq!(
                    der_bytes[0], 0x30,
                    "DER certificate should start with SEQUENCE tag"
                );
            }
            Err(e) => panic!("Failed to load DER certificate: {:?}", e),
        }
    }

    #[test]
    fn test_load_certificate_invalid_format() {
        // Path relative to the crate root
        let cert_path = Path::new("tests/test_certificates/invalid_format.txt");
        let result = load_certificate_from_file(cert_path);

        assert!(result.is_err(), "Should fail to load invalid certificate");
        match result {
            Err(Error::InvalidCertificateFormat { path, .. }) => {
                assert_eq!(path, cert_path);
            }
            Err(e) => panic!("Expected InvalidCertificateFormat error, got: {:?}", e),
            Ok(_) => panic!("Should not succeed loading invalid certificate"),
        }
    }

    #[test]
    fn test_pem_and_der_certificates_produce_same_der() {
        // Both PEM and DER files contain the same certificate
        let pem_path = Path::new("tests/test_certificates/valid_cert.pem");
        let der_path = Path::new("tests/test_certificates/valid_cert.der");

        let pem_result = load_certificate_from_file(pem_path);
        let der_result = load_certificate_from_file(der_path);

        assert!(
            pem_result.is_ok(),
            "PEM certificate should load successfully"
        );
        assert!(
            der_result.is_ok(),
            "DER certificate should load successfully"
        );

        let pem_der = pem_result.unwrap();
        let der_der = der_result.unwrap();

        // Both should produce the same DER encoding
        assert_eq!(
            pem_der, der_der,
            "PEM and DER files should produce identical DER encodings"
        );
    }

    #[test]
    fn test_is_certificate_expired_valid() {
        // Our test certificate is valid for 10 years (3650 days)
        let cert_path = Path::new("tests/test_certificates/valid_cert.pem");
        let der_bytes =
            load_certificate_from_file(cert_path).expect("Failed to load test certificate");

        let result = is_certificate_expired(&der_bytes);
        assert!(result.is_ok(), "Certificate expiry check should succeed");
        assert!(!result.unwrap(), "Test certificate should not be expired");
    }

    #[test]
    fn test_constant_time_compare_all_zeros() {
        let a = vec![0u8; 100];
        let b = vec![0u8; 100];
        assert!(
            constant_time_compare(&a, &b),
            "All zeros should compare equal"
        );
    }

    #[test]
    fn test_constant_time_compare_single_bit_difference() {
        let mut a = vec![0u8; 32];
        let mut b = vec![0u8; 32];
        b[16] = 0x01; // Single bit difference in the middle

        assert!(
            !constant_time_compare(&a, &b),
            "Single bit difference should be detected"
        );

        // Test at different positions
        a = vec![0u8; 32];
        b = vec![0u8; 32];
        b[0] = 0x80; // First byte
        assert!(
            !constant_time_compare(&a, &b),
            "Difference at start should be detected"
        );

        a = vec![0u8; 32];
        b = vec![0u8; 32];
        b[31] = 0x01; // Last byte
        assert!(
            !constant_time_compare(&a, &b),
            "Difference at end should be detected"
        );
    }

    #[test]
    fn test_constant_time_compare_empty_slices() {
        let a: Vec<u8> = vec![];
        let b: Vec<u8> = vec![];
        assert!(
            constant_time_compare(&a, &b),
            "Empty slices should compare equal"
        );
    }
}
