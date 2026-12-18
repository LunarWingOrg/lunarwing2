//! Identity for the two deliveries of a Jobs → Activity event (WI#1217).
//!
//! Allocate before spawning a write: `job_events.id` orders database inserts,
//! which can race each other and the live broadcast. No persistence round trip
//! should delay a worker or be required for a live-only event.

use std::sync::atomic::{AtomicI64, Ordering};

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

const STORED_ID: &str = "_lw_activity_id";

/// Compare as a string within one job. The time prefix orders emissions, even
/// in the same clock tick. The random suffix keeps identities disjoint across
/// daemon restarts without exposing a global event count.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ActivityId(String);

impl ActivityId {
    pub(crate) fn next() -> Self {
        static LAST: AtomicI64 = AtomicI64::new(0);
        let now = Utc::now().timestamp_micros();
        let advance = |last: i64| now.max(last.saturating_add(1));
        let previous = LAST
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                Some(advance(last))
            })
            .unwrap_or_default();
        Self(format!("{:019}-{}", advance(previous), Uuid::new_v4()))
    }

    /// Only the daemon assigns IDs. Always replace any worker-supplied value
    /// after redaction, before cloning the payload for persistence.
    pub(crate) fn stamp(data: &mut Value) -> Self {
        let id = Self::next();
        if data.is_object() {
            data[STORED_ID] = Value::String(id.0.clone());
        } else {
            // JobEventPayload also permits non-object JSON. Keep its original
            // shape on read without reserving a second worker field.
            *data = serde_json::json!({ (STORED_ID): { "id": id, "value": data.take() } });
        }
        id
    }

    pub(crate) fn from_stamped(data: &Value) -> Option<Self> {
        let stamp = data.get(STORED_ID)?;
        let id = stamp.as_str().or_else(|| stamp.get("id")?.as_str())?;
        Some(Self(id.to_owned()))
    }

    /// Project daemon metadata onto the history envelope, outside worker data.
    pub(crate) fn take(data: &mut Value) -> Option<Self> {
        match data.as_object_mut()?.remove(STORED_ID)? {
            Value::String(id) => Some(Self(id)),
            Value::Object(mut wrapper) => {
                let Value::String(id) = wrapper.remove("id")? else {
                    return None;
                };
                *data = wrapper.remove("value")?;
                Some(Self(id))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamping_preserves_non_object_payloads() {
        for value in [
            Value::Null,
            serde_json::json!("text"),
            serde_json::json!([1]),
        ] {
            let mut data = value.clone();
            let id = ActivityId::stamp(&mut data);
            assert_eq!(ActivityId::from_stamped(&data).as_ref(), Some(&id));
            assert_eq!(ActivityId::take(&mut data), Some(id));
            assert_eq!(data, value);
        }
    }

    #[test]
    fn identity_survives_out_of_order_saves_and_equal_payloads() {
        let mut rows = Vec::new();
        let mut ids = Vec::new();
        for _ in 0..1_100 {
            let mut data = serde_json::json!({"message": "repeat", "_lw_activity_id": "forged"});
            ids.push(ActivityId::stamp(&mut data));
            rows.push(data);
        }
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        let mut replay = Vec::new();
        for mut row in rows.into_iter().rev() {
            replay.push(ActivityId::take(&mut row));
            assert_eq!(row, serde_json::json!({"message": "repeat"}));
            assert_eq!(ActivityId::take(&mut row), None);
        }
        replay.sort();
        assert_eq!(replay, ids.into_iter().map(Some).collect::<Vec<_>>());
    }
}
