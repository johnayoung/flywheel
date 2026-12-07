use crate::auth::write_private;
use crate::remote::Tailscale;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TLS_DIR: &str = "tls";
pub const CA_CERT_FILE: &str = "ca-cert.pem";
pub const CA_KEY_FILE: &str = "ca-key.pem";
pub const CA_VALIDITY: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
pub const LEAF_VALIDITY: Duration = Duration::from_secs(14 * 24 * 3600);
pub const RENEW_BEFORE: Duration = Duration::from_secs(5 * 24 * 3600);
pub const REFRESH_PERIOD: Duration = Duration::from_secs(60);
const CLOCK_SKEW: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TlsMode {
    #[default]
    Off,
    Auto,
    Files {
        cert: PathBuf,
        key: PathBuf,
    },
}

impl TlsMode {
    pub fn is_on(&self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl fmt::Display for TlsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str("off"),
            Self::Auto => f.write_str("auto"),
            Self::Files { cert, key } => write!(f, "{},{}", cert.display(), key.display()),
        }
    }
}

pub fn parse_mode(raw: &str) -> Result<TlsMode, String> {
    let raw = raw.trim();
    match raw.to_ascii_lowercase().as_str() {
        "auto" | "on" => return Ok(TlsMode::Auto),
        "off" | "" => return Ok(TlsMode::Off),
        _ => {}
    }
    let Some((cert, key)) = raw.split_once(',') else {
        return Err(format!(
            "{raw:?}: expected auto, off, or CERT,KEY (a PEM certificate chain and its key)"
        ));
    };
    let (cert, key) = (cert.trim(), key.trim());
    if cert.is_empty() || key.is_empty() || key.contains(',') {
        return Err(format!(
            "{raw:?}: expected CERT,KEY (two PEM file paths, comma-separated)"
        ));
    }
    Ok(TlsMode::Files {
        cert: PathBuf::from(cert),
        key: PathBuf::from(key),
    })
}

mod ca;
mod names;
mod serving;
pub use ca::*;
pub use names::*;
pub use serving::*;

#[cfg(test)]
mod tests;
