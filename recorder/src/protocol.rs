//! Newline-delimited JSON spoken with the Python gateway.
//!
//! Requests arrive on stdin as `{"id": 1, "op": "start", ...}`. Every request gets
//! exactly one reply carrying the same `id` and `ok`. Unsolicited events
//! (`ready`, `ended`) carry an `event` field instead of an `id`.
use std::{fmt, num::NonZeroU64};

use serde::{de::Error as _, Deserialize, Deserializer};
use songbird::{
    id::{ChannelId, GuildId, UserId},
    ConnectionInfo,
};

pub const PROTOCOL: u32 = 1;

#[derive(Debug, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    /// Create a recording and join with the supplied voice credentials.
    Start(Voice),
    /// Fresh credentials for an active recording (voice server or session moved).
    Update(Voice),
    /// Finalise the recording and leave.
    Stop {
        guild_id: Snowflake,
        #[serde(default)]
        reason: Option<String>,
    },
}

/// Voice credentials from the gateway's VOICE_STATE_UPDATE / VOICE_SERVER_UPDATE.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct Voice {
    pub guild_id: Snowflake,
    pub channel_id: Snowflake,
    pub user_id: Snowflake,
    pub session_id: String,
    pub endpoint: String,
    pub token: String,
}

impl Voice {
    pub fn info(&self) -> ConnectionInfo {
        ConnectionInfo {
            channel_id: ChannelId::from(self.channel_id.0),
            endpoint: self.endpoint.clone(),
            guild_id: GuildId::from(self.guild_id.0),
            session_id: self.session_id.clone(),
            token: self.token.clone(),
            user_id: UserId::from(self.user_id.0),
        }
    }
}

impl fmt::Debug for Voice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The session ID and token authenticate the voice connection: never log them.
        f.debug_struct("Voice")
            .field("guild_id", &self.guild_id)
            .field("channel_id", &self.channel_id)
            .field("user_id", &self.user_id)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// Discord IDs travel as strings: they exceed the exact integer range of JSON numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Snowflake(pub NonZeroU64);

impl Snowflake {
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl<'de> Deserialize<'de> for Snowflake {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.is_empty() || value.len() > 20 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(D::Error::custom("expected a Discord ID string"));
        }
        value
            .parse::<NonZeroU64>()
            .map(Snowflake)
            .map_err(|_| D::Error::custom("expected a Discord ID string"))
    }
}

/// Bounded, single-line text for manifests and logs.
pub fn clean_reason(value: Option<String>, default: &str) -> String {
    let value = value.unwrap_or_default();
    let cleaned: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    if cleaned.trim().is_empty() {
        default.to_owned()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start() -> &'static str {
        r#"{"id":7,"op":"start","guild_id":"1234567890123456789","channel_id":"2","user_id":"3",
            "session_id":"session-secret","endpoint":"voice.example:443","token":"token-secret"}"#
    }

    #[test]
    fn start_requests_keep_snowflake_precision() {
        let request: Request = serde_json::from_str(start()).unwrap();
        assert_eq!(request.id, 7);
        let Command::Start(voice) = request.command else {
            panic!("expected start")
        };
        assert_eq!(voice.guild_id.get(), 1_234_567_890_123_456_789);
        let info = voice.info();
        assert_eq!(info.channel_id.0.get(), 2);
        assert_eq!(info.endpoint, "voice.example:443");
    }

    #[test]
    fn voice_credentials_are_not_logged() {
        let request: Request = serde_json::from_str(start()).unwrap();
        let text = format!("{request:?}");
        assert!(!text.contains("session-secret") && !text.contains("token-secret"));
        assert!(text.contains("voice.example"));
    }

    #[test]
    fn invalid_ids_and_unknown_operations_are_rejected() {
        for line in [
            r#"{"id":1,"op":"stop","guild_id":1}"#,
            r#"{"id":1,"op":"stop","guild_id":"0"}"#,
            r#"{"id":1,"op":"stop","guild_id":"+5"}"#,
            r#"{"id":1,"op":"stop","guild_id":"99999999999999999999"}"#,
            r#"{"id":1,"op":"delete","guild_id":"5"}"#,
            r#"{"op":"stop","guild_id":"5"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(line).is_err(), "{line}");
        }
        let stop: Request = serde_json::from_str(r#"{"id":2,"op":"stop","guild_id":"5"}"#).unwrap();
        assert!(matches!(stop.command, Command::Stop { reason: None, .. }));
    }

    #[test]
    fn reasons_are_single_line_and_bounded() {
        assert_eq!(clean_reason(Some("a\nb\u{7}".into()), "x"), "ab");
        assert_eq!(clean_reason(Some(" \n".into()), "default"), "default");
        assert_eq!(clean_reason(None, "default"), "default");
        assert_eq!(
            clean_reason(Some("é".repeat(500)), "x").chars().count(),
            200
        );
    }
}
