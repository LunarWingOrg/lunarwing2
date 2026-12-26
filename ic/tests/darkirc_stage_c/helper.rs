//! Test executable for the private /home runner. The helper, compatibility
//! checks, CLI and key manager are unchanged; only the DM transport is supplied.

#[cfg(unix)]
mod peers;
#[cfg(unix)]
#[path = "../../src/bin/lunarwing-darkirc-key-helper/unix.rs"]
// This custom executable has no libtest harness to consume the helper's
// #[cfg(test)] imports and fixtures. The normal binary tests still lint them.
#[allow(dead_code, unused_imports)]
mod unix;

#[cfg(unix)]
use lunarwing::darkirc_key_manager::{
    KeyManagerError, PublicFingerprint, Result, TenantPaths, VerificationIntent,
};
#[cfg(unix)]
use unix::verification::{Direction, EncryptedDm};

#[cfg(unix)]
struct IsolatedPeers {
    times: std::cell::RefCell<std::vec::IntoIter<i64>>,
}

#[cfg(unix)]
impl EncryptedDm for IsolatedPeers {
    fn now(&self) -> Result<i64> {
        if let Some(time) = self.times.borrow_mut().next() {
            return Ok(time);
        }
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| KeyManagerError::InvalidExchangeState)?
            .as_secs();
        i64::try_from(seconds).map_err(|_| KeyManagerError::InvalidExchangeState)
    }

    fn deliver(
        &self,
        paths: &TenantPaths,
        intent: &VerificationIntent,
        direction: Direction,
        message: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let home = std::env::var("HOME").map_err(|_| KeyManagerError::InvalidTenant)?;
        let pair = home
            .strip_prefix("/home/stage-c-op-")
            .and_then(|name| name.strip_suffix("-a"))
            .ok_or(KeyManagerError::InvalidTenant)?;
        let peer = TenantPaths::for_tenant(&format!("stage-c-op-{pair}-b"), Some(0), Some(0))?;
        let local = (paths.darkirc_dir(), intent.contact_name.as_str());
        let remote = (peer.darkirc_dir(), "alice");
        let public = peers::installed_field(local.0, local.1, "dm_chacha_public")
            .map_err(|_| KeyManagerError::InvalidContact)?;
        if PublicFingerprint::from_encoded_public_key(&public)?.as_str() != intent.peer_fingerprint
        {
            return Err(KeyManagerError::FingerprintMismatch);
        }
        let fault = std::env::var("TEST_DM_FAULT").unwrap_or_default();
        let (from, to, corrupt) = match direction {
            Direction::ToPeer => (local, remote, fault == "outbound"),
            Direction::ToLocal => (remote, local, fault == "inbound"),
        };
        if direction == Direction::ToLocal && fault == "interrupt" {
            // Lose the process between deliveries, before any verdict exists.
            eprintln!("fixture: interrupted after peer decryption");
            std::process::exit(75);
        }
        let message: &[u8] = match (direction, fault.as_str()) {
            (Direction::ToPeer, "missing") => return Err(KeyManagerError::InvalidRoundTrip),
            (Direction::ToPeer, "wrong-request") => b"stage-c-request:another-intent",
            (Direction::ToLocal, "wrong-echo") => b"stage-c-reply:another-intent",
            _ => message,
        };
        peers::deliver(from, to, message, corrupt).map_err(|_| KeyManagerError::InvalidRoundTrip)
    }
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    // Cargo may enumerate custom test targets with libtest options. Only the
    // namespace runner supplies a real helper invocation.
    if std::env::args()
        .nth(1)
        .is_none_or(|arg| arg.starts_with('-'))
    {
        return std::process::ExitCode::SUCCESS;
    }
    if std::env::var("LUNARWING_DARKIRC_STAGE_C_SANDBOX").as_deref() != Ok("1")
        || !std::path::Path::new("/home/.stage-c-sandbox").is_file()
    {
        return std::process::ExitCode::FAILURE;
    }
    // Only this test executable can control observation and decision times.
    let times = std::env::var("TEST_DM_TIMES").unwrap_or_default();
    let Ok(times) = times
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<Vec<_>, _>>()
    else {
        return std::process::ExitCode::FAILURE;
    };
    unix::main(Some(&IsolatedPeers {
        times: std::cell::RefCell::new(times.into_iter()),
    }))
}

#[cfg(not(unix))]
fn main() {}
