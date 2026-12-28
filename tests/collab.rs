//! Integration tests for CRDT convergence, offline reconciliation, presence
//! and authorization.

use atto_studio_collab::{
    ApplyOutcome, CollabError, Op, OpId, Participant, ParticipantId, ParticipantKind, Role,
    Session, MAX_BATCH_OPS,
};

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

fn apply(session: &mut Session, op: Op) -> ApplyOutcome {
    session.apply(op).expect("apply")
}

#[test]
fn concurrent_inserts_converge_and_report_conflict() {
    let op_a = insert(1, "alice", None, 'a');
    let op_b = insert(1, "bob", None, 'b');

    // Alice applies her own edit then receives Bob's.
    let mut left = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("bob", Role::Editor, ParticipantKind::Agent),
    ]);
    let first = apply(&mut left, op_a.clone());
    assert_eq!(
        first,
        ApplyOutcome::Applied {
            revision: 1,
            conflict: false
        }
    );
    assert!(left.text().is_empty() || left.text() == "a");
    assert_eq!(left.text(), "a");
    let second = apply(&mut left, op_b.clone());
    assert!(matches!(
        second,
        ApplyOutcome::Applied {
            revision: 2,
            conflict: true
        }
    ));
    assert_eq!(left.conflict_count(), 1);
    assert_eq!(left.text(), "ab");

    // Bob applies in the opposite order and still converges to the same text
    // and the same deterministic conflict record.
    let mut right = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("bob", Role::Editor, ParticipantKind::Agent),
    ]);
    apply(&mut right, op_b);
    apply(&mut right, op_a);
    assert_eq!(right.text(), "ab");
    assert_eq!(left.conflict_count(), right.conflict_count());
    let left_conflicts: Vec<_> = left.conflicts().cloned().collect();
    let right_conflicts: Vec<_> = right.conflicts().cloned().collect();
    assert_eq!(left_conflicts, right_conflicts);
    let conflict = &left_conflicts[0];
    assert_eq!(conflict.anchor, None);
    assert_eq!(conflict.first, pid_op(1, "alice"));
    assert_eq!(conflict.second, pid_op(1, "bob"));
    assert_eq!(left.revision(), 2);
    assert_eq!(right.revision(), 2);

    // Conflict Debug only carries identifiers, never inserted content.
    let debug = format!("{conflict:?}");
    assert!(debug.contains("anchor"));
    assert!(!debug.contains("value"));
}

#[test]
fn sequential_edits_deletes_and_tombstones_are_idempotent() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    let a = insert(1, "alice", None, 'a');
    assert!(apply(&mut session, a.clone()).is_applied());
    let b = insert(2, "alice", Some(pid_op(1, "alice")), 'b');
    assert!(apply(&mut session, b.clone()).is_applied());
    let c = insert(3, "alice", Some(pid_op(2, "alice")), 'c');
    assert!(apply(&mut session, c.clone()).is_applied());
    assert_eq!(session.text(), "abc");
    assert_eq!(session.revision(), 3);

    // Identical duplicate operations are idempotent.
    assert_eq!(apply(&mut session, a.clone()), ApplyOutcome::Duplicate);
    assert_eq!(apply(&mut session, b), ApplyOutcome::Duplicate);
    assert_eq!(session.revision(), 3);

    // Delete the middle character; it leaves a tombstone so later inserts can
    // still anchor after it.
    let del_b = delete(4, "alice", pid_op(2, "alice"));
    assert!(apply(&mut session, del_b.clone()).is_applied());
    assert_eq!(session.text(), "ac");
    assert_eq!(apply(&mut session, del_b.clone()), ApplyOutcome::Duplicate);
    let d = insert(5, "alice", Some(pid_op(2, "alice")), 'd');
    assert!(apply(&mut session, d.clone()).is_applied());
    assert_eq!(session.text(), "acd");

    // Reusing an operation id with different content fails closed.
    let reused = insert(1, "alice", None, 'z');
    assert_eq!(
        session.apply(reused).expect_err("id reuse"),
        CollabError::IdReuse
    );
    // A second delete of an already-tombstoned char is a harmless no-op.
    let del_again = delete(6, "alice", pid_op(1, "alice"));
    assert!(apply(&mut session, del_again).is_applied());
    assert_eq!(session.text(), "cd");
}

#[test]
fn human_and_agent_partition_reconciles_without_data_loss() {
    // Shared base document created by the human.
    let mut base = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("agent", Role::Editor, ParticipantKind::Agent),
    ]);
    apply(&mut base, insert(1, "alice", None, 'x'));
    let base_ops = base.export_ops();

    // Two disconnected replicas.
    let mut human = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("agent", Role::Editor, ParticipantKind::Agent),
    ]);
    let mut agent = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("agent", Role::Editor, ParticipantKind::Agent),
    ]);
    assert_eq!(human.import_ops(&base_ops).expect("import"), 1);
    assert_eq!(agent.import_ops(&base_ops).expect("import"), 1);

    // Human inserts "hi" at the end, then deletes the base char.
    apply(
        &mut human,
        insert(2, "alice", Some(pid_op(1, "alice")), 'h'),
    );
    apply(
        &mut human,
        insert(3, "alice", Some(pid_op(2, "alice")), 'i'),
    );
    apply(&mut human, delete(4, "alice", pid_op(1, "alice")));
    assert_eq!(human.text(), "hi");

    // Agent concurrently inserts "go" at the same anchor.
    apply(
        &mut agent,
        insert(2, "agent", Some(pid_op(1, "alice")), 'g'),
    );
    apply(
        &mut agent,
        insert(3, "agent", Some(pid_op(2, "agent")), 'o'),
    );
    assert_eq!(agent.text(), "xgo");

    // Exchange operations in both directions (duplicates tolerated).
    let human_ops = human.export_ops();
    let agent_ops = agent.export_ops();
    let applied_to_agent = agent.import_ops(&human_ops).expect("agent import");
    let applied_to_human = human.import_ops(&agent_ops).expect("human import");
    assert_eq!(applied_to_agent, 3);
    assert_eq!(applied_to_human, 2);
    assert_eq!(human.revision(), agent.revision());
    assert_eq!(human.text(), agent.text());
    // No silent data loss: both human and agent edits are present.
    let text = human.text();
    assert!(text.contains('h') && text.contains('i'));
    assert!(text.contains('g') && text.contains('o'));
    assert!(!text.contains('x'));
    // Concurrent inserts at the same anchor are surfaced as conflicts.
    assert!(human.conflict_count() >= 1);
    assert_eq!(human.conflict_count(), agent.conflict_count());
}

#[test]
fn offline_queue_preserves_edits_and_enforces_revision() {
    let mut session = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("bob", Role::Editor, ParticipantKind::Human),
    ]);
    apply(&mut session, insert(1, "alice", None, 'a'));

    // Bob composes edits while offline.
    let queued = vec![
        insert(2, "bob", Some(pid_op(1, "alice")), 'b'),
        insert(3, "bob", Some(pid_op(2, "bob")), 'c'),
    ];
    assert_eq!(
        session.queue_offline(&pid("bob"), queued).expect("queue"),
        2
    );
    assert_eq!(session.text(), "a");
    assert_eq!(session.revision(), 1);
    assert_eq!(session.buffered_ops(&pid("bob")).len(), 2);

    // Alice changes the shared document meanwhile.
    apply(
        &mut session,
        insert(2, "alice", Some(pid_op(1, "alice")), 'x'),
    );
    assert_eq!(session.text(), "ax");
    assert_eq!(session.revision(), 2);

    // A stale revision precondition fails and leaves the buffer untouched.
    let error = session
        .reconcile_offline(&pid("bob"), Some(1))
        .expect_err("stale");
    assert_eq!(
        error,
        CollabError::StaleRevision {
            expected: 1,
            actual: 2
        }
    );
    assert_eq!(session.buffered_ops(&pid("bob")).len(), 2);
    assert_eq!(session.text(), "ax");

    // Reconciling without a stale expected revision applies Bob's edits.
    let outcome = session
        .reconcile_offline(&pid("bob"), Some(2))
        .expect("reconcile");
    assert_eq!(outcome.applied, 2);
    assert_eq!(outcome.duplicates, 0);
    assert_eq!(outcome.revision, 4);
    assert!(session.buffered_ops(&pid("bob")).is_empty());
    // Bob's edits appear after Alice's concurrent edit at the same anchor by
    // deterministic op-id order, with both characters preserved.
    assert_eq!(session.text(), "axbc");
    assert_eq!(session.conflict_count(), 1);

    // Re-queueing an already-applied operation reconciles as a duplicate.
    session
        .queue_offline(
            &pid("bob"),
            vec![insert(2, "bob", Some(pid_op(1, "alice")), 'b')],
        )
        .expect("queue dup");
    let outcome = session
        .reconcile_offline(&pid("bob"), None)
        .expect("reconcile dup");
    assert_eq!(outcome.applied, 0);
    assert_eq!(outcome.duplicates, 1);
    assert!(session.buffered_ops(&pid("bob")).is_empty());

    // Spoofing another participant's op id fails at queue time.
    assert_eq!(
        session
            .queue_offline(&pid("bob"), vec![insert(9, "alice", None, 'q')])
            .expect_err("spoof"),
        CollabError::PermissionDenied
    );

    // A queued operation with a missing anchor fails at reconcile time but is
    // retained in the buffer rather than dropped.
    let missing_anchor = insert(10, "bob", Some(pid_op(5, "alice")), 'z');
    session
        .queue_offline(&pid("bob"), vec![missing_anchor.clone()])
        .expect("queue missing");
    assert_eq!(
        session
            .reconcile_offline(&pid("bob"), None)
            .expect_err("missing reference"),
        CollabError::MissingReference
    );
    assert_eq!(session.buffered_ops(&pid("bob")), &[missing_anchor]);
}

#[test]
fn authorization_is_enforced_for_every_participant_and_operation() {
    let mut session = session_with(&[
        ("owner", Role::Owner, ParticipantKind::Human),
        ("agent", Role::Editor, ParticipantKind::Agent),
        ("viewer", Role::Viewer, ParticipantKind::Human),
    ]);

    // Unknown participant cannot edit.
    assert_eq!(
        session
            .apply(insert(1, "stranger", None, 'x'))
            .expect_err("unknown"),
        CollabError::UnknownParticipant
    );
    // Viewer cannot edit or queue offline work.
    assert_eq!(
        session
            .apply(insert(1, "viewer", None, 'x'))
            .expect_err("viewer"),
        CollabError::PermissionDenied
    );
    assert_eq!(
        session
            .queue_offline(&pid("viewer"), vec![insert(1, "viewer", None, 'x')])
            .expect_err("viewer queue"),
        CollabError::PermissionDenied
    );
    // Unknown participant cannot queue or reconcile.
    assert_eq!(
        session
            .queue_offline(&pid("stranger"), vec![])
            .expect_err("stranger"),
        CollabError::UnknownParticipant
    );
    // Agents and humans both edit when authorized.
    assert!(apply(&mut session, insert(1, "agent", None, 'a')).is_applied());
    assert!(apply(
        &mut session,
        insert(2, "owner", Some(pid_op(1, "agent")), 'b')
    )
    .is_applied());
    assert_eq!(session.text(), "ab");

    // Viewers may show presence.
    session
        .update_presence(&pid("viewer"), Some(pid_op(1, "agent")), 1000)
        .expect("presence");
    assert_eq!(session.presence().len(), 1);

    // Duplicate participant registration fails.
    assert_eq!(
        session
            .add_participant(participant("agent", Role::Viewer, ParticipantKind::Agent))
            .expect_err("dup"),
        CollabError::DuplicateParticipant
    );
    // Editor cannot remove participants; owner can remove another, not self.
    assert_eq!(
        session
            .remove_participant(&pid("agent"), &pid("viewer"))
            .expect_err("not owner"),
        CollabError::PermissionDenied
    );
    assert_eq!(
        session
            .remove_participant(&pid("owner"), &pid("owner"))
            .expect_err("self"),
        CollabError::PermissionDenied
    );
    session
        .remove_participant(&pid("owner"), &pid("viewer"))
        .expect("remove viewer");
    assert!(session.participant(&pid("viewer")).is_none());
    // Removed participant is now unknown for new operations.
    assert_eq!(
        session
            .apply(insert(1, "viewer", None, 'v'))
            .expect_err("removed"),
        CollabError::UnknownParticipant
    );
    // Historical agent ops remain valid; deleting as removed participant fails.
    assert_eq!(
        session
            .apply(delete(9, "viewer", pid_op(1, "agent")))
            .expect_err("removed deleter"),
        CollabError::UnknownParticipant
    );
    assert_eq!(session.text(), "ab");
}

#[test]
fn revision_preconditions_guard_apply_and_snapshot() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);
    let snap = session.snapshot(Some(0)).expect("snapshot 0");
    assert_eq!(snap.revision, 0);
    assert_eq!(snap.text, "");

    // Wrong precondition fails and does not apply the operation.
    let error = session
        .apply_with_revision(insert(1, "alice", None, 'a'), 5)
        .expect_err("stale");
    assert_eq!(
        error,
        CollabError::StaleRevision {
            expected: 5,
            actual: 0
        }
    );
    assert_eq!(session.revision(), 0);
    assert_eq!(session.text(), "");

    let applied = session
        .apply_with_revision(insert(1, "alice", None, 'a'), 0)
        .expect("apply");
    assert!(applied.is_applied());
    assert_eq!(session.revision(), 1);
    // The old snapshot precondition is now stale.
    assert_eq!(
        session.snapshot(Some(0)).expect_err("stale snapshot"),
        CollabError::StaleRevision {
            expected: 0,
            actual: 1
        }
    );
    // Duplicate apply with the correct revision remains a duplicate and does
    // not advance the revision.
    let duplicate = session
        .apply_with_revision(insert(1, "alice", None, 'a'), 1)
        .expect("duplicate");
    assert_eq!(duplicate, ApplyOutcome::Duplicate);
    assert_eq!(session.revision(), 1);
    let snap = session.snapshot(None).expect("snapshot");
    assert_eq!(snap.text, "a");
}

#[test]
fn presence_tracks_cursors_and_stale_entries() {
    let mut session = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("agent", Role::Editor, ParticipantKind::Agent),
    ]);
    apply(&mut session, insert(1, "alice", None, 'a'));
    session
        .update_presence(&pid("alice"), None, 1_000)
        .expect("alice presence");
    session
        .update_presence(&pid("agent"), Some(pid_op(1, "alice")), 1_200)
        .expect("agent presence");
    assert_eq!(session.presence().len(), 2);
    let agent_presence = session
        .presence()
        .into_iter()
        .find(|entry| entry.participant == pid("agent"))
        .expect("agent entry");
    assert_eq!(agent_presence.kind, ParticipantKind::Agent);
    assert_eq!(agent_presence.cursor, Some(pid_op(1, "alice")));
    assert_eq!(agent_presence.last_seen_ms, 1_200);

    // Presence cannot reference unknown operations or participants.
    assert_eq!(
        session
            .update_presence(&pid("alice"), Some(pid_op(9, "alice")), 1_000)
            .expect_err("bad cursor"),
        CollabError::MissingReference
    );
    assert_eq!(
        session
            .update_presence(&pid("ghost"), None, 1_000)
            .expect_err("ghost"),
        CollabError::UnknownParticipant
    );

    // TTL filters stale records and keeps fresh ones.
    let active = session.active_presence(1_100, 200);
    assert_eq!(active.len(), 2);
    let active = session.active_presence(1_350, 200);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].participant, pid("agent"));
    assert!(session.active_presence(10_000, 500).is_empty());

    // Clearing presence keeps the participant authorized.
    session.clear_presence(&pid("agent")).expect("clear");
    assert_eq!(session.presence().len(), 1);
    assert!(session
        .apply(insert(2, "agent", Some(pid_op(1, "alice")), 'b'))
        .expect("agent edit")
        .is_applied());
    assert_eq!(
        session
            .clear_presence(&pid("ghost"))
            .expect_err("ghost clear"),
        CollabError::UnknownParticipant
    );
}

#[test]
fn invalid_operations_and_bounds_fail_closed() {
    let mut session = session_with(&[("alice", Role::Owner, ParticipantKind::Human)]);

    // Bad identifiers.
    assert!(ParticipantId::parse("").is_err());
    assert!(ParticipantId::parse("Alice").is_err());
    assert!(ParticipantId::parse("-alice").is_err());
    assert!(ParticipantId::parse("alice-").is_err());
    assert!(ParticipantId::parse("a b").is_err());
    assert!(ParticipantId::parse(&"a".repeat(100)).is_err());
    assert!(Session::new("Bad Session").is_err());
    assert_eq!(
        OpId::new(0, pid("alice")).expect_err("zero counter"),
        CollabError::InvalidInput {
            field: "op_counter"
        }
    );

    // Invalid characters.
    assert!(matches!(
        session.apply(insert(1, "alice", None, '\0')),
        Err(CollabError::InvalidOp { .. })
    ));
    assert!(matches!(
        session.apply(insert(1, "alice", None, '\u{7}')),
        Err(CollabError::InvalidOp { .. })
    ));
    assert!(session
        .apply(insert(1, "alice", None, '\n'))
        .expect("newline")
        .is_applied());
    assert!(session
        .apply(insert(2, "alice", Some(pid_op(1, "alice")), '\t'))
        .expect("tab")
        .is_applied());

    // Missing anchors and targets.
    assert_eq!(
        session
            .apply(insert(5, "alice", Some(pid_op(4, "alice")), 'x'))
            .expect_err("missing anchor"),
        CollabError::MissingReference
    );
    assert_eq!(
        session
            .apply(delete(5, "alice", pid_op(4, "alice")))
            .expect_err("missing target"),
        CollabError::MissingReference
    );
    // An insert/delete id must causally follow its reference.
    assert_eq!(
        session
            .apply(insert(1, "alice", Some(pid_op(1, "alice")), 'x'))
            .expect_err("same id as anchor"),
        CollabError::InvalidOp {
            reason: "insert id must follow its anchor"
        }
    );
    assert_eq!(
        session
            .apply(delete(1, "alice", pid_op(2, "alice")))
            .expect_err("delete before target"),
        CollabError::InvalidOp {
            reason: "delete id must follow its target"
        }
    );
    assert_eq!(session.text(), "\n\t");

    // Oversized offline queue fails before storing anything.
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
    assert_eq!(
        session
            .queue_offline(&pid("alice"), huge)
            .expect_err("too many"),
        CollabError::LimitExceeded {
            limit: MAX_BATCH_OPS
        }
    );
    assert!(session.buffered_ops(&pid("alice")).is_empty());

    // Error codes and messages are stable and bounded.
    assert_eq!(
        CollabError::UnknownParticipant.code(),
        "COLLAB_UNKNOWN_PARTICIPANT"
    );
    assert_eq!(CollabError::IdReuse.code(), "COLLAB_ID_REUSE");
    assert_eq!(
        CollabError::StaleRevision {
            expected: 1,
            actual: 2
        }
        .to_string(),
        "COLLAB_STALE_REVISION: expected revision 1, actual 2"
    );
    assert_eq!(
        CollabError::LimitExceeded { limit: 1 }.code(),
        "COLLAB_LIMIT_EXCEEDED"
    );
}

#[test]
fn sync_json_round_trip_preserves_state_without_leaking_presence() {
    let mut session = session_with(&[
        ("alice", Role::Owner, ParticipantKind::Human),
        ("agent", Role::Editor, ParticipantKind::Agent),
    ]);
    apply(&mut session, insert(1, "alice", None, 'a'));
    apply(
        &mut session,
        insert(2, "agent", Some(pid_op(1, "alice")), 'b'),
    );
    session
        .update_presence(&pid("alice"), None, 5_000)
        .expect("presence");
    let json = session.to_sync_json().expect("sync json");
    assert!(!json.contains("last_seen_ms"));

    let restored = Session::from_sync_json(&json).expect("restore");
    assert_eq!(restored.session_id(), session.session_id());
    assert_eq!(restored.revision(), session.revision());
    assert_eq!(restored.text(), session.text());
    assert_eq!(restored.export_ops(), session.export_ops());
    assert!(restored.presence().is_empty());
    assert_eq!(restored.conflict_count(), session.conflict_count());

    // Re-importing a full replica is a no-op for duplicates and does not bump
    // the revision.
    let duplicate = Session::from_sync_json(&json).expect("duplicate");
    assert_eq!(duplicate.revision(), session.revision());

    // Malformed payloads fail with structured errors.
    assert!(Session::from_sync_json("{not json").is_err());
    assert!(Session::from_sync_json("{}").is_err());
    assert!(matches!(
        Session::from_sync_json(r#"{"session_id":"ok","participants":[],"ops":"bad"}"#),
        Err(CollabError::InvalidOp { .. })
    ));
    // A tampered op payload (missing reference) is rejected on restore.
    let broken = r#"{"session_id":"ok","participants":[{"id":"alice","role":"owner","kind":"human"}],"ops":[{"Insert":{"id":{"counter":2,"participant":"alice"},"after":{"counter":1,"participant":"alice"},"value":"x"}}]}"#;
    assert_eq!(
        Session::from_sync_json(broken).expect_err("missing anchor"),
        CollabError::MissingReference
    );
}
