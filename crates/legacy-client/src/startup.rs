use std::fmt;

use serde::de::{
    self, value::MapAccessDeserializer, DeserializeSeed, MapAccess, SeqAccess, Visitor,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::Registration;

const MAX_ISSUES: usize = 4096;
const MAX_PLUGIN_BYTES: usize = 1024;
const MAX_ERROR_BYTES: usize = 16 * 1024;

/// A per-plugin failure reported during legacy worker startup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupIssue {
    pub family: String,
    pub plugin: String,
    pub error: String,
}

/// Explicit full table sent by an existing worker after loading additional entrypoints.
/// Both lists are required here. The ready handshake also supports older workers without issues.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct RegistrationSnapshot {
    #[serde(deserialize_with = "registrations")]
    pub registrations: Vec<Registration>,
    #[serde(deserialize_with = "issues")]
    pub issues: Vec<StartupIssue>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct Startup {
    #[serde(rename = "type", deserialize_with = "ready_tag")]
    _tag: (),
    #[serde(deserialize_with = "registrations")]
    pub registrations: Vec<Registration>,
    #[serde(default)]
    pub reload_hooks: bool,
    #[serde(default)]
    pub reload_transaction_v2: bool,
    #[serde(default)]
    pub generation_host_v1: bool,
    #[serde(default)]
    pub plugin_unload_v1: bool,
    #[serde(default)]
    pub plugin_reconcile_v1: bool,
    #[serde(default)]
    pub plugin_reconcile_all_v1: bool,
    #[serde(default, deserialize_with = "issues")]
    pub issues: Vec<StartupIssue>,
}

fn ready_tag<'de, D: Deserializer<'de>>(input: D) -> Result<(), D::Error> {
    if String::deserialize(input)? != "ready" {
        return Err(de::Error::custom("expected ready as first frame"));
    }
    Ok(())
}

fn registrations<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Registration>, D::Error> {
    Vec::<Value>::deserialize(input)?
        .into_iter()
        .map(|row| {
            // The router supplies defaults for local registrations. In particular,
            // never turn a missing worker sudo flag into permission to use sudo.
            if !matches!(row["dialect"].as_str(), Some("pyro" | "modify"))
                || !matches!(row["kind"].as_str(), Some("message" | "edited" | "raw"))
                || !row["sudo"].is_boolean()
                || row["builtin"] == true
            {
                return Err(de::Error::custom("invalid legacy registration"));
            }
            serde_json::from_value(row).map_err(de::Error::custom)
        })
        .collect()
}

fn issues<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<StartupIssue>, D::Error> {
    struct IssueList;

    impl<'de> Visitor<'de> for IssueList {
        type Value = Vec<StartupIssue>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "an array of at most {MAX_ISSUES} startup issues")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut issues = Vec::new();
            while issues.len() < MAX_ISSUES {
                let Some(issue) = seq.next_element_seed(IssueObject)? else {
                    return Ok(issues);
                };
                issues.push(issue);
            }
            if seq.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many legacy startup issues"));
            }
            Ok(issues)
        }
    }

    input.deserialize_seq(IssueList)
}

// Require a JSON object for each entry. The derived field decoder also
// rejects duplicate or missing fields and skips unknown fields in place.
struct IssueObject;

impl<'de> DeserializeSeed<'de> for IssueObject {
    type Value = StartupIssue;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        input.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for IssueObject {
    type Value = StartupIssue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a legacy startup issue object")
    }

    fn visit_map<A: MapAccess<'de>>(self, fields: A) -> Result<Self::Value, A::Error> {
        let issue = StartupIssue::deserialize(MapAccessDeserializer::new(fields))?;
        if issue.family != "legacy" {
            return Err(de::Error::custom("expected legacy startup issue family"));
        }
        if issue.plugin.len() > MAX_PLUGIN_BYTES || issue.plugin.trim().is_empty() {
            return Err(de::Error::custom("invalid startup issue plugin ID"));
        }
        if issue.error.len() > MAX_ERROR_BYTES || issue.error.trim().is_empty() {
            return Err(de::Error::custom("invalid startup issue error message"));
        }
        Ok(issue)
    }
}
