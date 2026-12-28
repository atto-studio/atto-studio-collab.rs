//! Additive contract tests for collaborative document editing.
//!
//! These exercise only the public API and cover boundaries and negative
//! cases not asserted by `tests/collab.rs`: identifier length limits,
//! participant caps, causal-order validation across participants, unicode
//! inserts, same-participant concurrent inserts (no conflict), import
//! ordering and batch limits, empty reconciliation, presence TTL edges,
//! removal side effects, and sync-JSON exclusions.

use atto_studio_collab::{
    ApplyOutcome, CollabError, Op, OpId, Participant, ParticipantId, ParticipantKind, Role,
    Session, MAX_BATCH_OPS, MAX_ID_LEN, MAX_PARTICIPANTS,
};
use std::str::FromStr;

fn pid(name: &str) -> ParticipantId {
    ParticipantId::parse(name).expect("participant id")
}

fn pid_op(counter: u64, name: &str) -> OpId {
    OpId::new(counter, pid(name)).expect("op id")
}

fn participant(name: &str, role: Role, kind: ParticipantKind) -> Participant {
    Participant {
        id: pid(name),
        role,
        kind,
    }
}

fn insert(counter: u64, name: &str, after: Option<OpId>, value: char) -> Op {
    Op::Insert {
        id: pid_op(counter, name),
        after,
        value,
    }
}

fn delete(counter: u64, name: &str, target: OpId) -> Op {
    Op::Delete {
        id: pid_op(counter, name),
        target,
    }
}

fn session_with(people: &[(&str, Role, ParticipantKind)]) -> Session {
    let mut session = Session::new("doc-1").expect("session");
    for (name, role, kind) in people {
        session
            .add_participant(participant(name, *role, *kind))
            .expect("participant");
    }
    session
}

#[test]
fn identifier_and_op_id_boundaries() {
    assert!(ParticipantId::parse(&"a".repeat(MAX_ID_LEN)).is_ok());
    assert_eq!(
        ParticipantId::parse(&"a".repeat(MAX_ID_LEN + 1))
            .expect_err("too long")
            .code(),
        "COLLAB_INVALID_INPUT"
    );
    assert!(ParticipantId::parse("1st").is_ok());
    assert!(ParticipantId::parse("a_b-c9").is_ok());
    assert!(Session::new(&"s".repeat(MAX_ID_LEN)).is_ok());
    assert!(Session::new(&"s".repeat(MAX_ID_LEN + 1)).is_err());
    assert!(Session::new("").is_err());
    assert!(Session::new("-doc").is_err());
    assert!(Session::new("doc-").is_err());

    assert_eq!(pid_op(3, "alice").to_string(), "3@alice");
    assert!(pid_op(1, "alice") < pid_op(1, "bob"));
    assert!(pid_op(1, "bob") < pid_op(2, "alice"));
    assert_eq!(
        ParticipantId::from_str("alice").expect("from_str"),
        pid("alice")
    );
    assert_eq!(
        ParticipantId::try_from("Bad".to_owned())
            .expect_err("try_from")
            .code(),
        "COLLAB_INVALID_INPUT"
    );
    assert_eq!(pid("alice").to_string(), "alice");
    assert_eq!(String::from(pid("alice")), "alice");
}

#[test]
fn role_capability_matrix() {
    assert!(Role::Owner.can_edit());
    assert!(Role::Editor.can_edit());
    assert!(!Role::Viewer.can_edit());
    assert!(Role::Owner.can_manage());
    assert!(!Role::Editor.can_manage());
    assert!(!Role::Viewer.can_manage());
    // Role has no Ord impl; privilege is expressed only via can_edit/can_manage.
}

#[test]
fn participant_cap_is_enforced() {
    let mut session = Session::new("doc-1").expect("session");
    for index in 0..MAX_PARTICIPANTS {
        session
            .add_participant(participant(
                &format!("p{index}"),
                Role::Viewer,
                ParticipantKind::Human,
            ))
            .expect("participant within cap");
    }
    assert_eq!(
        session
            .add_participant(participant("extra", Role::Viewer, ParticipantKind::Human))
            .expect_err("over cap"),
        CollabError::LimitExceeded {
            limit: MAX_PARTICIPANTS
        }
    );
}

#[test]
fn unicode_inserts_and_causal_order_across_participants() {
    let mut session = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("bob", Role::Editor, ParticipantKind::Human),
    ]);
    assert!(session
        .apply(insert(1, "alice", None, 'é'))
        .expect("unicode insert")
        .is_applied());
    assert!(session
        .apply(insert(2, "bob", Some(pid_op(1, "alice")), '🦀'))
        .expect("emoji insert")
        .is_applied());
    assert_eq!(session.text(), "é🦀");

    // An insert id must follow its anchor in the total OpId order, even
    // when the anchor belongs to another participant.
    assert_eq!(
        session
            .apply(insert(1, "bob", Some(pid_op(2, "bob")), 'x'))
            .expect_err("id not after anchor"),
        CollabError::InvalidOp {
            reason: "insert id must follow its anchor"
        }
    );
    assert_eq!(
        session
            .apply(delete(1, "alice", pid_op(2, "bob")))
            .expect_err("delete id not after target"),
        CollabError::InvalidOp {
            reason: "delete id must follow its target"
        }
    );
    // Op::id() reports the delete id as well.
    let del = delete(3, "alice", pid_op(1, "alice"));
    assert_eq!(del.id(), &pid_op(3, "alice"));
    assert_eq!(session.text(), "é🦀");
}

#[test]
fn same_participant_concurrent_inserts_do_not_record_conflicts() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    session.apply(insert(1, "alice", None, 'a')).expect("first");
    let second = session
        .apply(insert(2, "alice", None, 'b'))
        .expect("second");
    assert_eq!(
        second,
        ApplyOutcome::Applied {
            revision: 2,
            conflict: false
        }
    );
    assert_eq!(session.conflict_count(), 0);
    assert!(session.conflicts().next().is_none());
    // Deterministic order: lower OpId renders first at the same anchor.
    assert_eq!(session.text(), "ab");
}

#[test]
fn import_ops_sorts_and_enforces_batch_limit() {
    let mut source = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    source.apply(insert(1, "alice", None, 'a')).expect("a");
    source
        .apply(insert(2, "alice", Some(pid_op(1, "alice")), 'b'))
        .expect("b");
    source
        .apply(insert(3, "alice", Some(pid_op(2, "alice")), 'c'))
        .expect("c");
    let mut ops = source.export_ops();
    // export_ops is already in OpId order; reverse it to prove import sorts.
    ops.reverse();
    let mut replica = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    assert_eq!(replica.import_ops(&ops).expect("import reversed"), 3);
    assert_eq!(replica.text(), "abc");
    // Re-importing the same batch applies nothing new.
    assert_eq!(replica.import_ops(&ops).expect("re-import"), 0);
    assert_eq!(replica.revision(), 3);

    // A batch over MAX_BATCH_OPS is rejected before any op is applied.
    let huge: Vec<Op> = (0..=MAX_BATCH_OPS)
        .map(|index| {
            insert(
                u64::try_from(index + 1).expect("counter"),
                "alice",
                None,
                'x',
            )
        })
        .collect();
    let before = replica.revision();
    assert_eq!(
        replica.import_ops(&huge).expect_err("batch limit"),
        CollabError::LimitExceeded {
            limit: MAX_BATCH_OPS
        }
    );
    assert_eq!(replica.revision(), before);
}

#[test]
fn empty_reconcile_and_unknown_reconcile() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    let outcome = session
        .reconcile_offline(&pid("alice"), None)
        .expect("empty reconcile");
    assert_eq!(outcome.applied, 0);
    assert_eq!(outcome.duplicates, 0);
    assert_eq!(outcome.revision, 0);
    assert_eq!(outcome.conflicts, 0);
    assert!(session.buffered_ops(&pid("ghost")).is_empty());
    assert_eq!(
        session
            .reconcile_offline(&pid("ghost"), None)
            .expect_err("unknown reconcile"),
        CollabError::UnknownParticipant
    );
}

#[test]
fn presence_ttl_edges_and_overwrite() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    session.apply(insert(1, "alice", None, 'a')).expect("a");
    session
        .update_presence(&pid("alice"), None, 1_200)
        .expect("presence");
    // A record slightly in the future is still within TTL of `now`.
    assert_eq!(session.active_presence(1_100, 200).len(), 1);
    // TTL 0 keeps only records seen exactly at `now`.
    assert_eq!(session.active_presence(1_200, 0).len(), 1);
    assert!(session.active_presence(1_201, 0).is_empty());
    // Updating presence overwrites the previous record.
    session
        .update_presence(&pid("alice"), Some(pid_op(1, "alice")), 1_300)
        .expect("overwrite");
    assert_eq!(session.presence().len(), 1);
    assert_eq!(session.presence()[0].last_seen_ms, 1_300);
    assert_eq!(session.presence()[0].cursor, Some(pid_op(1, "alice")));
    // Clearing twice is harmless for a registered participant.
    session.clear_presence(&pid("alice")).expect("clear");
    session.clear_presence(&pid("alice")).expect("clear again");
    assert!(session.presence().is_empty());
}

#[test]
fn removal_clears_presence_and_offline_buffers() {
    let mut session = session_with(&[
        ("owner", Role::Owner, ParticipantKind::Human),
        ("bob", Role::Editor, ParticipantKind::Human),
    ]);
    session.apply(insert(1, "owner", None, 'a')).expect("a");
    session
        .update_presence(&pid("bob"), None, 100)
        .expect("presence");
    session
        .queue_offline(
            &pid("bob"),
            vec![insert(2, "bob", Some(pid_op(1, "owner")), 'b')],
        )
        .expect("queue");
    assert_eq!(session.buffered_ops(&pid("bob")).len(), 1);

    assert_eq!(
        session
            .remove_participant(&pid("ghost"), &pid("bob"))
            .expect_err("unknown actor"),
        CollabError::UnknownParticipant
    );
    assert_eq!(
        session
            .remove_participant(&pid("owner"), &pid("ghost"))
            .expect_err("unknown target"),
        CollabError::UnknownParticipant
    );
    session
        .remove_participant(&pid("owner"), &pid("bob"))
        .expect("remove bob");
    assert!(session.presence().is_empty());
    assert!(session.buffered_ops(&pid("bob")).is_empty());
    assert_eq!(session.text(), "a");
}

#[test]
fn sync_json_excludes_offline_buffers_and_rejects_oversized_payloads() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    session.apply(insert(1, "alice", None, 'a')).expect("a");
    session
        .queue_offline(
            &pid("alice"),
            vec![insert(2, "alice", Some(pid_op(1, "alice")), 'b')],
        )
        .expect("queue");
    let json = session.to_sync_json().expect("sync json");
    let restored = Session::from_sync_json(&json).expect("restore");
    assert_eq!(restored.text(), "a");
    assert!(restored.buffered_ops(&pid("alice")).is_empty());

    // The serde impl for Session round-trips through a JSON string.
    let serialized = serde_json::to_string(&session).expect("serialize session");
    let deserialized: Session = serde_json::from_str(&serialized).expect("deserialize session");
    assert_eq!(deserialized.text(), "a");
    assert_eq!(deserialized.revision(), 1);

    // Oversized payloads are a limit error before parsing.
    let huge = " ".repeat(8 * 1024 * 1024 + 1);
    assert_eq!(
        Session::from_sync_json(&huge)
            .expect_err("oversized")
            .code(),
        "COLLAB_LIMIT_EXCEEDED"
    );
    // Missing participants/ops and duplicate participants fail closed.
    assert!(Session::from_sync_json(r#"{"session_id":"ok","ops":[]}"#).is_err());
    assert!(Session::from_sync_json(r#"{"session_id":"ok","participants":[]}"#).is_err());
    let duplicate = r#"{"session_id":"ok","participants":[{"id":"alice","role":"owner","kind":"human"},{"id":"alice","role":"editor","kind":"human"}],"ops":[]}"#;
    assert_eq!(
        Session::from_sync_json(duplicate).expect_err("duplicate participant"),
        CollabError::DuplicateParticipant
    );
}

#[test]
fn session_debug_does_not_leak_document_text() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    session.apply(insert(1, "alice", None, 'z')).expect("z");
    let debug = format!("{session:?}");
    assert!(debug.contains("doc-1"));
    assert!(!debug.contains("'z'"));
    assert!(!debug.contains("text"));
}

#[test]
fn all_error_codes_are_stable() {
    let cases = [
        (
            CollabError::InvalidInput { field: "x" },
            "COLLAB_INVALID_INPUT",
        ),
        (
            CollabError::UnknownParticipant,
            "COLLAB_UNKNOWN_PARTICIPANT",
        ),
        (
            CollabError::DuplicateParticipant,
            "COLLAB_DUPLICATE_PARTICIPANT",
        ),
        (CollabError::PermissionDenied, "COLLAB_PERMISSION_DENIED"),
        (CollabError::IdReuse, "COLLAB_ID_REUSE"),
        (CollabError::MissingReference, "COLLAB_MISSING_REFERENCE"),
        (CollabError::InvalidOp { reason: "x" }, "COLLAB_INVALID_OP"),
        (
            CollabError::StaleRevision {
                expected: 1,
                actual: 2,
            },
            "COLLAB_STALE_REVISION",
        ),
        (
            CollabError::LimitExceeded { limit: 1 },
            "COLLAB_LIMIT_EXCEEDED",
        ),
    ];
    for (error, code) in cases {
        assert_eq!(error.code(), code, "{error}");
    }
}
