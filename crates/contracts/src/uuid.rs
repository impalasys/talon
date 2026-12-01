// Copyright (C) 2026 Impala Systems, Inc.
// SPDX-License-Identifier: AGPL-3.0-only

/// Generate a canonical UUIDv7 string.
///
/// Talon uses UUIDv7 for IDs that are also storage keys and therefore must
/// preserve chronological ordering under lexicographic key scans. Do not add
/// semantic prefixes, suffixes, hashes, or role names to these IDs.
pub fn v7() -> String {
    uuid::Uuid::now_v7().to_string()
}

pub fn session_id() -> String {
    v7()
}

pub fn session_message_id() -> String {
    session_message_id_after("")
}

static SESSION_MESSAGE_IDS: std::sync::Mutex<uuid::ContextV7> =
    std::sync::Mutex::new(uuid::ContextV7::new());

/// Allocate a transcript key after a causal predecessor, including one created
/// by another process whose UUIDv7 counter is independent of this process's.
pub fn session_message_id_after(predecessor: &str) -> String {
    let context = SESSION_MESSAGE_IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    message_uuid_after(&context, uuid::Uuid::parse_str(predecessor).ok()).to_string()
}

fn message_uuid_after(context: &uuid::ContextV7, predecessor: Option<uuid::Uuid>) -> uuid::Uuid {
    let candidate = uuid::Uuid::new_v7(uuid::Timestamp::now(context));
    let Some(predecessor) = predecessor.filter(|id| id.get_version_num() == 7) else {
        return candidate;
    };
    if candidate > predecessor {
        return candidate;
    }

    // Moving to the next millisecond orders after every independent counter in
    // the predecessor's millisecond. Advance the shared context too, so later
    // queued messages remain after this reply even if the local clock lags.
    let millis = (predecessor.as_u128() >> 80) as u64 + 1;
    uuid::Uuid::new_v7(uuid::Timestamp::from_unix(
        context,
        millis / 1000,
        ((millis % 1000) * 1_000_000) as u32,
    ))
}

pub fn channel_message_id() -> String {
    v7()
}

pub fn session_submission_id() -> String {
    v7()
}

pub fn session_attempt_id() -> String {
    v7()
}

pub fn resource_version() -> String {
    v7()
}

pub fn event_id() -> String {
    v7()
}

pub fn scheduler_handle() -> String {
    v7()
}

pub fn worker_id() -> String {
    v7()
}

pub fn process_id() -> String {
    v7()
}

pub fn request_id() -> String {
    v7()
}

pub fn auth_record_id() -> String {
    v7()
}

pub fn unique_name(prefix: &str) -> String {
    format!("{}-{}", prefix, v7())
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_message_ids_are_canonical_uuid_v7() {
        let id = super::session_message_id();
        let parsed = uuid::Uuid::parse_str(&id).expect("id should parse as UUID");

        assert_eq!(parsed.get_version_num(), 7);
        assert_eq!(id, parsed.to_string());
    }

    #[test]
    fn generated_v7_ids_sort_in_creation_order_within_process() {
        let first = super::v7();
        let second = super::v7();

        assert!(first < second);
    }

    #[test]
    fn message_ids_follow_a_remote_process_and_preserve_local_order() {
        let context = uuid::ContextV7::new();
        let now = uuid::Uuid::now_v7();
        let remote_millis = (now.as_u128() >> 80) as u64 + 1000;
        // The largest valid UUIDv7 suffix simulates a remote counter that our
        // independent local counter cannot overtake within this millisecond.
        let remote =
            uuid::Uuid::from_u128(((remote_millis as u128) << 80) | 0x7fff_bfff_ffff_ffff_ffff);
        let reply = super::message_uuid_after(&context, Some(remote));
        let queued_user = super::message_uuid_after(&context, None);
        let next_reply = super::message_uuid_after(&context, Some(queued_user));

        assert!(remote < reply && reply < queued_user && queued_user < next_reply);
        assert_eq!(reply.get_version_num(), 7);
        assert_eq!(reply.get_variant(), uuid::Variant::RFC4122);
    }

    #[test]
    fn message_ids_accept_legacy_non_uuid_predecessors() {
        let id = super::session_message_id_after("user-1");
        assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 7);
    }
}
