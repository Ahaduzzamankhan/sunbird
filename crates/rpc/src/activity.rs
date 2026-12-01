//! The `SET_ACTIVITY` activity: Discord's Rich Presence fields and limits.
//!
//! Unknown fields are kept, so a newer library that sends one is not penalised,
//! and the conversion to Phoenix's presence shape is here too.

use std::collections::BTreeMap;

use serde::{
   Deserialize,
   Serialize,
};
use serde_json::Value;

const MAX_TEXT: usize = 128;
const MAX_ASSET: usize = 256;
const MAX_URL: usize = 512;
const MAX_BUTTONS: usize = 2;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Activity {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub name:       Option<String>,
   #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
   pub kind:       Option<u8>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub url:        Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub created_at: Option<i64>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub details:    Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub state:      Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub timestamps: Option<Timestamps>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub assets:     Option<Assets>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub party:      Option<Party>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub secrets:    Option<Secrets>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub buttons:    Option<Vec<Button>>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub instance:   Option<bool>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub flags:      Option<u32>,
   #[serde(flatten)]
   pub extra:      BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Timestamps {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub start: Option<i64>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub end:   Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Assets {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub large_image: Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub large_text:  Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub small_image: Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub small_text:  Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Party {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub id:   Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub size: Option<[u32; 2]>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Secrets {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub join:     Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub spectate: Option<String>,
   #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
   pub matched:  Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Button {
   pub label: String,
   pub url:   String,
}

/// The field and the problem, never the value: activity text can be private.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid {
   pub field:   &'static str,
   pub problem: &'static str,
}

impl Invalid {
   const fn new(field: &'static str, problem: &'static str) -> Self {
      Self { field, problem }
   }
}

impl std::fmt::Display for Invalid {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      write!(formatter, "{} {}", self.field, self.problem)
   }
}

impl std::error::Error for Invalid {}

impl Activity {
   pub fn validate(&self) -> Result<(), Invalid> {
      check_text("name", self.name.as_deref(), MAX_TEXT, "is longer than 128 characters")?;
      check_text("details", self.details.as_deref(), MAX_TEXT, "is longer than 128 characters")?;
      check_text("state", self.state.as_deref(), MAX_TEXT, "is longer than 128 characters")?;
      check_text("url", self.url.as_deref(), MAX_URL, "is longer than 512 characters")?;
      if let Some(timestamps) = &self.timestamps {
         let stamps = [
            ("timestamps.start", timestamps.start),
            ("timestamps.end", timestamps.end),
         ];
         for (field, value) in stamps {
            if value.is_some_and(|value| value < 0) {
               return Err(Invalid::new(field, "is negative"));
            }
         }
      }
      if let Some(assets) = &self.assets {
         check_text(
            "assets.large_image",
            assets.large_image.as_deref(),
            MAX_ASSET,
            "is longer than 256 characters",
         )?;
         check_text(
            "assets.small_image",
            assets.small_image.as_deref(),
            MAX_ASSET,
            "is longer than 256 characters",
         )?;
         check_text(
            "assets.large_text",
            assets.large_text.as_deref(),
            MAX_TEXT,
            "is longer than 128 characters",
         )?;
         check_text(
            "assets.small_text",
            assets.small_text.as_deref(),
            MAX_TEXT,
            "is longer than 128 characters",
         )?;
      }
      if let Some(party) = &self.party {
         check_text("party.id", party.id.as_deref(), MAX_TEXT, "is longer than 128 characters")?;
         if let Some([current, max]) = party.size
            && (current == 0 || max == 0 || current > max)
         {
            return Err(Invalid::new("party.size", "needs 0 < current <= max"));
         }
      }
      if let Some(secrets) = &self.secrets {
         check_text(
            "secrets.join",
            secrets.join.as_deref(),
            MAX_TEXT,
            "is longer than 128 characters",
         )?;
         check_text(
            "secrets.spectate",
            secrets.spectate.as_deref(),
            MAX_TEXT,
            "is longer than 128 characters",
         )?;
         check_text(
            "secrets.match",
            secrets.matched.as_deref(),
            MAX_TEXT,
            "is longer than 128 characters",
         )?;
      }
      if let Some(buttons) = &self.buttons {
         if buttons.len() > MAX_BUTTONS {
            return Err(Invalid::new("buttons", "holds more than 2 entries"));
         }
         for button in buttons {
            check_text(
               "buttons.label",
               Some(button.label.as_str()),
               32,
               "is longer than 32 characters",
            )?;
            check_text(
               "buttons.url",
               Some(button.url.as_str()),
               MAX_URL,
               "is longer than 512 characters",
            )?;
            if !(button.url.starts_with("https://") || button.url.starts_with("http://")) {
               return Err(Invalid::new("buttons.url", "is not an http(s) URL"));
            }
         }
      }
      Ok(())
   }

   /// The presence activity for this payload: the application id always comes
   /// from the handshake, never from the payload, so one app cannot show
   /// another's name or open its links. `name` is the application's name from
   /// Discord, when the platform could look it up.
   #[must_use]
   pub fn presence(&self, client_id: &str, name: Option<String>) -> Value {
      let name = name
         .or_else(|| self.name.clone())
         .unwrap_or_else(|| client_id.to_owned());
      let Ok(mut value) = serde_json::to_value(self) else {
         return serde_json::json!({
            "application_id": client_id,
            "name": name,
            "type": 0,
            "instance": false,
         });
      };
      let Some(map) = value.as_object_mut() else {
         return serde_json::json!({
            "application_id": client_id,
            "name": name,
            "type": 0,
            "instance": false,
         });
      };
      map.insert("application_id".to_owned(), Value::String(client_id.to_owned()));
      map.insert("name".to_owned(), Value::String(name));
      map.entry("type".to_owned()).or_insert_with(|| Value::from(0));
      map.entry("instance".to_owned())
         .or_insert_with(|| Value::Bool(false));
      if let Some(timestamps) = map.get_mut("timestamps").and_then(Value::as_object_mut) {
         for key in ["start", "end"] {
            if let Some(value) = timestamps.get(key).and_then(Value::as_i64) {
               timestamps.insert(key.to_owned(), Value::from(milliseconds(value)));
            }
         }
      }
      value
   }
}

/// Presence timestamps are milliseconds. Some clients send unix seconds,
/// which the client then reads as 1970 and counts out as decades.
const fn milliseconds(value: i64) -> i64 {
   if value > 0 && value < 100_000_000_000 {
      value.saturating_mul(1000)
   } else {
      value
   }
}

fn check_text(
   field: &'static str,
   value: Option<&str>,
   max: usize,
   problem: &'static str,
) -> Result<(), Invalid> {
   match value {
      Some(value) if value.chars().count() > max => Err(Invalid::new(field, problem)),
      _ => Ok(()),
   }
}

#[cfg(test)]
mod tests {
   use serde_json::json;

   use super::*;

   #[test]
   fn keeps_a_valid_activity() {
      let activity: Activity = serde_json::from_value(json!({
         "details": "In a group",
         "state": "Competitive",
         "timestamps": { "start": 1_700_000_000 },
         "assets": { "large_image": "map", "large_text": "Numbani" },
         "party": { "id": "party", "size": [2, 5] },
         "instance": true,
      }))
      .unwrap();
      assert!(activity.validate().is_ok());
   }

   #[test]
   fn rejects_oversized_text_without_echoing_it() {
      let activity = Activity {
         state: Some("x".repeat(129)),
         ..Activity::default()
      };
      let invalid = activity.validate().unwrap_err();
      assert_eq!(invalid.field, "state");
      assert!(!invalid.to_string().contains("xxx"));
   }

   #[test]
   fn rejects_a_party_that_is_larger_than_its_maximum() {
      let activity = Activity {
         party: Some(Party {
            id:   None,
            size: Some([6, 3]),
         }),
         ..Activity::default()
      };
      assert!(activity.validate().is_err());
   }

   #[test]
   fn rejects_more_than_two_buttons() {
      let button = Button {
         label: "Join".to_owned(),
         url:   "https://discord.com".to_owned(),
      };
      let activity = Activity {
         buttons: Some(vec![button.clone(), button.clone(), button]),
         ..Activity::default()
      };
      assert!(activity.validate().is_err());
   }

   #[test]
   fn the_handshake_owns_the_application_id_and_name() {
      let activity: Activity = serde_json::from_value(json!({
         "name": "Spoofed",
         "application_id": "999999999999999999",
         "details": "Testing",
      }))
      .unwrap();
      let presence = activity.presence("123456789012345678", Some("Real App".to_owned()));
      assert_eq!(presence["application_id"], "123456789012345678");
      assert_eq!(presence["name"], "Real App");
      assert_eq!(presence["details"], "Testing");
      assert_eq!(presence["type"], 0);
   }

   #[test]
   fn seconds_become_milliseconds_in_the_presence() {
      let activity: Activity = serde_json::from_value(json!({
         "timestamps": { "start": 1_700_000_000, "end": 1_700_000_600 },
      }))
      .unwrap();
      let presence = activity.presence("1", None);
      assert_eq!(presence["timestamps"]["start"], 1_700_000_000_000_i64);
      assert_eq!(presence["timestamps"]["end"], 1_700_000_600_000_i64);
   }

   #[test]
   fn milliseconds_stay_milliseconds_in_the_presence() {
      let activity: Activity = serde_json::from_value(json!({
         "timestamps": { "start": 1_700_000_000_000_i64 },
      }))
      .unwrap();
      let presence = activity.presence("1", None);
      assert_eq!(presence["timestamps"]["start"], 1_700_000_000_000_i64);
   }

   #[test]
   fn unknown_fields_survive_the_presence_conversion() {
      let activity: Activity = serde_json::from_value(json!({
         "details": "Testing",
         "future_field": { "nested": true },
      }))
      .unwrap();
      let presence = activity.presence("1", None);
      assert_eq!(presence["future_field"]["nested"], true);
   }
}
