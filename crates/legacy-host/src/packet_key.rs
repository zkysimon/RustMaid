use pagermaid_model::Event;
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PacketKey {
    Parent(u64),
    Contents(u64),
}

impl PacketKey {
    pub(crate) fn new(packet_id: Option<u64>, event: &Event) -> serde_json::Result<Self> {
        if let Some(id) = packet_id {
            return Ok(Self::Parent(id));
        }
        let mut hash = DefaultHasher::new();
        serde_json::to_vec(event)?.hash(&mut hash);
        Ok(Self::Contents(hash.finish()))
    }
}
