//! Measure both encrypted deliveries before submitting a Stage C decision.

use lunarwing::darkirc_key_manager::{
    ExchangeStatus, KeyManagerError, ROUNDTRIP_SCHEMA, Result, RoundTripAttestation,
    RoundTripOutcome, TenantPaths, VerificationIntent, VerificationOutcome, confirm_verification,
    read_verification_intent,
};

use super::random_exchange_id;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    ToPeer,
    ToLocal,
}

/// The transport returns the recipient's decrypted bytes. `None` means the
/// recipient observed decryption failure. An interruption or missing observation
/// is an error, leaving the original intent resumable.
pub(crate) trait EncryptedDm {
    fn deliver(
        &self,
        paths: &TenantPaths,
        intent: &VerificationIntent,
        direction: Direction,
        message: &[u8],
    ) -> Result<Option<Vec<u8>>>;

    fn now(&self) -> Result<i64> {
        super::unix_now()
    }
}

fn measure(
    paths: &TenantPaths,
    intent: &VerificationIntent,
    transport: &dyn EncryptedDm,
) -> Result<Option<RoundTripAttestation>> {
    // A resumed attempt uses the same durable challenge but a fresh probe.
    // Distinct request/reply prefixes exclude a reflection of the first DM.
    let probe = format!(
        "{}:{}:{}",
        intent.transaction_id,
        intent.challenge,
        random_exchange_id()
    );
    let request = format!("stage-c-request:{probe}");
    let Some(received) = transport.deliver(paths, intent, Direction::ToPeer, request.as_bytes())?
    else {
        return Ok(None);
    };
    let echo = received
        .strip_prefix(b"stage-c-request:")
        .filter(|value| *value == probe.as_bytes())
        .ok_or(KeyManagerError::InvalidRoundTrip)?;
    let reply = [b"stage-c-reply:".as_slice(), echo].concat();
    let Some(returned) = transport.deliver(paths, intent, Direction::ToLocal, &reply)? else {
        return Ok(None);
    };
    if returned != reply {
        return Err(KeyManagerError::InvalidRoundTrip);
    }
    Ok(Some(RoundTripAttestation {
        schema: ROUNDTRIP_SCHEMA.to_owned(),
        challenge: intent.challenge.clone(),
        transcript: intent.transcript.clone(),
        peer_fingerprint: intent.peer_fingerprint.clone(),
        contact_id: intent.contact_id.clone(),
        generation: intent.generation,
        outbound_decrypted: true,
        inbound_decrypted: true,
        observed_at: transport.now()?,
    }))
}

pub(super) fn measure_and_confirm(
    paths: &TenantPaths,
    scope: &str,
    contact: &str,
    transport: &dyn EncryptedDm,
) -> Result<(VerificationOutcome, ExchangeStatus)> {
    let intent = read_verification_intent(paths, scope, contact)?;
    let evidence = measure(paths, &intent, transport)?;
    // In particular, a negative observation carries no attestation. Never
    // apply it to a different transaction after an interrupted exchange.
    if read_verification_intent(paths, scope, contact)? != intent {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let outcome = if evidence.is_some() {
        RoundTripOutcome::Verified
    } else {
        RoundTripOutcome::Failed
    };
    confirm_verification(
        paths,
        scope,
        contact,
        outcome,
        evidence.as_ref(),
        transport.now()?,
    )
}
