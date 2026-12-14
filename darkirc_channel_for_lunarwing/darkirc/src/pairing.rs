use super::channel_host::{self, LogLevel};

pub(super) const CHANNEL_NAME: &str = "darkirc";

pub(super) fn request(nick: &str, principal: &str, send: impl FnOnce(&str) -> Result<(), String>) {
    let meta = serde_json::json!({ "nick": nick, "principal": principal }).to_string();
    let Ok(result) = channel_host::pairing_upsert_request(CHANNEL_NAME, principal, &meta) else {
        channel_host::log(LogLevel::Error, "Pairing upsert failed");
        return;
    };
    // The eight-byte code is below the scrubber floor. The adapter may
    // echo the entire reply in an error; keep both out of the host log.
    channel_host::log(
        LogLevel::Info,
        &format!("Pairing request for '{}': created={}", nick, result.created),
    );
    if result.created {
        let reply = format!(
            "To pair with this agent, run: lunarwing pairing approve {} {}",
            CHANNEL_NAME, result.code
        );
        if send(&reply).is_err() {
            channel_host::log(LogLevel::Error, "Failed to send pairing reply");
        }
    }
}
