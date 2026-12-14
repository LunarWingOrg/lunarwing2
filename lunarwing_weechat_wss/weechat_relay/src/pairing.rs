use super::channel_host::{self, LogLevel};

pub(super) const CHANNEL_NAME: &str = "weechat";

pub(super) fn pairing_instructions(code: &str) -> String {
    format!("To pair with this agent, run: lunarwing pairing approve {CHANNEL_NAME} {code}")
}

pub(super) fn request(
    buffer: &str,
    nick: &str,
    principal: &str,
    send: impl FnOnce(&str) -> Result<(), String>,
) {
    let meta = serde_json::json!({
        "buffer": buffer,
        "nick": nick,
        "principal": principal,
    })
    .to_string();
    let Ok(result) = channel_host::pairing_upsert_request(CHANNEL_NAME, principal, &meta) else {
        channel_host::log(LogLevel::Error, "Pairing upsert failed");
        return;
    };
    // Neither the short code nor an error echoing the reply can be left
    // to the daemon's long-secret scrubber.
    channel_host::log(
        LogLevel::Info,
        &format!("Pairing request for '{}': created={}", nick, result.created),
    );
    if result.created && send(&pairing_instructions(&result.code)).is_err() {
        channel_host::log(LogLevel::Error, "Failed to send pairing reply");
    }
}
