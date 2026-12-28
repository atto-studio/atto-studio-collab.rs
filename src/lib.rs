//! Collaborative document editing for [Atto Studio](https://github.com/atto-studio).
//!
//! The core is a deterministic Replicated Growable Array (RGA) sequence CRDT
//! over Unicode scalar values:
//!
//! * Every operation has a globally unique [`OpId`] `(counter, participant)`
//!   ordered by a Lamport-style total order. Inserts reference the id they
//!   follow (`after`); deletes tombstone a target id.
//! * Concurrent inserts anchored at the same position are ordered
//!   deterministically by [`OpId`], so replicas converge regardless of the
//!   order in which operations arrive. Deletes are tombstones and are
//!   idempotent.
//! * Convergence is distinct from semantic conflict: concurrent inserts at
//!   the same anchor are both preserved and reported in [`Session::conflicts`]
//!   so callers can surface a conflict UI without losing data.
//! * Participants are registered with a [`Role`] and [`ParticipantKind`]
//!   (human or agent). Unknown participants and read-only viewers cannot
//!   mutate the document, and every operation is authorized individually.
//! * [`Session::apply_with_revision`] and [`Session::snapshot`] enforce
//!   optimistic revision preconditions. Offline edits can be queued with
//!   [`Session::queue_offline`] and reconciled later with
//!   [`Session::reconcile_offline`]; failed reconciliations keep unsent
//!   operations buffered rather than dropping unsaved work.
//!
//! The crate is in-memory and transport-agnostic: it provides the replicated
//! state machine, not a network server or desktop rendering.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Maximum participants in one session.
pub const MAX_PARTICIPANTS: usize = 64;
/// Maximum applied operations in one document.
pub const MAX_DOC_OPS: usize = 100_000;
/// Maximum live (non-deleted) characters.
pub const MAX_DOC_CHARS: usize = 100_000;
/// Maximum operations accepted in one offline queue or import batch.
pub const MAX_BATCH_OPS: usize = 4096;
/// Maximum recorded concurrent-edit conflicts.
pub const MAX_CONFLICTS: usize = 1024;
/// Maximum identifier length.
pub const MAX_ID_LEN: usize = 48;

/// Structured collaboration errors. Display messages never contain document
/// content or raw operation payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollabError {
    /// A field failed validation.
    InvalidInput {
        /// Field name.
        field: &'static str,
    },
    /// The participant is not registered in the session.
    UnknownParticipant,
    /// A participant with this id already exists.
    DuplicateParticipant,
    /// The participant's role does not permit this operation.
    PermissionDenied,
    /// The same op id was reused with different content.
    IdReuse,
    /// An insert or delete referenced a nonexistent operation.
    MissingReference,
    /// An operation or document was malformed.
    InvalidOp {
        /// Stable reason label.
        reason: &'static str,
    },
    /// An optimistic revision precondition failed.
    StaleRevision {
        /// Revision expected by the caller.
        expected: u64,
        /// Current revision.
        actual: u64,
    },
    /// A bounded resource was exceeded.
    LimitExceeded {
        /// The limit that was exceeded.
        limit: usize,
    },
}

impl CollabError {
    /// Stable machine-readable code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "COLLAB_INVALID_INPUT",
            Self::UnknownParticipant => "COLLAB_UNKNOWN_PARTICIPANT",
            Self::DuplicateParticipant => "COLLAB_DUPLICATE_PARTICIPANT",
            Self::PermissionDenied => "COLLAB_PERMISSION_DENIED",
            Self::IdReuse => "COLLAB_ID_REUSE",
            Self::MissingReference => "COLLAB_MISSING_REFERENCE",
            Self::InvalidOp { .. } => "COLLAB_INVALID_OP",
            Self::StaleRevision { .. } => "COLLAB_STALE_REVISION",
            Self::LimitExceeded { .. } => "COLLAB_LIMIT_EXCEEDED",
        }
    }
}

impl fmt::Display for CollabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput { field } => write!(f, "{}: invalid field {field}", self.code()),
            Self::InvalidOp { reason } => write!(f, "{}: {reason}", self.code()),
            Self::StaleRevision { expected, actual } => write!(
                f,
                "{}: expected revision {expected}, actual {actual}",
                self.code()
            ),
            Self::LimitExceeded { limit } => write!(f, "{}: limit {limit}", self.code()),
            other => f.write_str(match other {
                Self::UnknownParticipant => "COLLAB_UNKNOWN_PARTICIPANT: unknown participant",
                Self::DuplicateParticipant => "COLLAB_DUPLICATE_PARTICIPANT: duplicate participant",
                Self::PermissionDenied => "COLLAB_PERMISSION_DENIED: role cannot edit",
                Self::IdReuse => "COLLAB_ID_REUSE: operation id reused with different content",
                Self::MissingReference => "COLLAB_MISSING_REFERENCE: referenced operation missing",
                Self::InvalidInput { .. }
                | Self::InvalidOp { .. }
                | Self::StaleRevision { .. }
                | Self::LimitExceeded { .. } => "COLLAB error",
            }),
        }
    }
}

impl std::error::Error for CollabError {}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Validated participant identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ParticipantId(String);

impl ParticipantId {
    /// Parse and validate an identifier.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::InvalidInput`] for malformed identifiers.
    pub fn parse(input: &str) -> Result<Self, CollabError> {
        if !valid_id(input) {
            return Err(CollabError::InvalidInput {
                field: "participant_id",
            });
        }
        Ok(Self(input.to_owned()))
    }

    /// Borrow the identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ParticipantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ParticipantId {
    type Error = CollabError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<ParticipantId> for String {
    fn from(value: ParticipantId) -> Self {
        value.0
    }
}

impl FromStr for ParticipantId {
    type Err = CollabError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Globally unique operation identity under a Lamport-style total order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpId {
    /// Lamport counter, strictly positive.
    pub counter: u64,
    /// Participant that created the operation.
    pub participant: ParticipantId,
}

impl OpId {
    /// Construct an operation id.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::InvalidInput`] when `counter == 0`.
    pub fn new(counter: u64, participant: ParticipantId) -> Result<Self, CollabError> {
        if counter == 0 {
            return Err(CollabError::InvalidInput {
                field: "op_counter",
            });
        }
        Ok(Self {
            counter,
            participant,
        })
    }
}

impl fmt::Display for OpId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.counter, self.participant)
    }
}

/// A replicated edit operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// Insert `value` immediately after `after` (or at the document start when
    /// `after` is `None`).
    Insert {
        /// Unique operation id.
        id: OpId,
        /// Anchor operation, or `None` for the start.
        after: Option<OpId>,
        /// Unicode scalar value inserted.
        value: char,
    },
    /// Tombstone the character created by `target`.
    Delete {
        /// Unique operation id.
        id: OpId,
        /// Operation id of the deleted character.
        target: OpId,
    },
}

impl Op {
    /// Operation id.
    #[must_use]
    pub fn id(&self) -> &OpId {
        match self {
            Self::Insert { id, .. } | Self::Delete { id, .. } => id,
        }
    }
}

/// Whether a participant is a human or an automated agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantKind {
    /// Human editor.
    Human,
    /// Agent/automation.
    Agent,
}

/// Authorization role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Full control including participant management.
    Owner,
    /// May edit the document and presence.
    Editor,
    /// Read-only observer.
    Viewer,
}

impl Role {
    /// Whether the role may apply operations.
    #[must_use]
    pub const fn can_edit(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }

    /// Whether the role may manage participants.
    #[must_use]
    pub const fn can_manage(self) -> bool {
        matches!(self, Self::Owner)
    }
}

/// Registered participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Participant {
    /// Unique id.
    pub id: ParticipantId,
    /// Authorization role.
    pub role: Role,
    /// Human or agent.
    pub kind: ParticipantKind,
}

/// Presence record for one participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Presence {
    /// Participant id.
    pub participant: ParticipantId,
    /// Human or agent.
    pub kind: ParticipantKind,
    /// Cursor anchor (insert-after position), or `None` for document start.
    pub cursor: Option<OpId>,
    /// Last update timestamp in milliseconds, supplied by the caller.
    pub last_seen_ms: u64,
}

/// A reported concurrent insert collision at the same anchor.
///
/// The operations converged deterministically; this record exists so callers
/// can distinguish a clean merge from a semantic conflict needing review.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conflict {
    /// Shared anchor, or `None` for the document start.
    pub anchor: Option<OpId>,
    /// First conflicting operation id (sorted).
    pub first: OpId,
    /// Second conflicting operation id (sorted).
    pub second: OpId,
}

/// Result of applying a single operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Operation applied, advancing the revision.
    Applied {
        /// New session revision.
        revision: u64,
        /// Whether a concurrent insert conflict was recorded.
        conflict: bool,
    },
    /// Identical operation was already applied.
    Duplicate,
}

impl ApplyOutcome {
    /// Whether the operation was newly applied.
    #[must_use]
    pub const fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }
}

/// Result of reconciling buffered offline operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileOutcome {
    /// Number of newly applied operations.
    pub applied: usize,
    /// Number of operations skipped as duplicates.
    pub duplicates: usize,
    /// Resulting session revision.
    pub revision: u64,
    /// Total conflicts recorded so far.
    pub conflicts: usize,
}

/// Revision-checked document snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Session revision the snapshot was taken at.
    pub revision: u64,
    /// Rendered text at that revision.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    value: char,
    deleted: bool,
}

#[derive(Debug, Default)]
struct Document {
    nodes: BTreeMap<OpId, Node>,
    children: BTreeMap<Option<OpId>, BTreeSet<OpId>>,
    ops: BTreeMap<OpId, Op>,
    live_chars: usize,
}

impl Document {
    fn text(&self) -> String {
        let mut out = String::new();
        let mut stack: Vec<OpId> = Vec::new();
        if let Some(roots) = self.children.get(&None) {
            stack.extend(roots.iter().rev().cloned());
        }
        while let Some(id) = stack.pop() {
            if let Some(node) = self.nodes.get(&id) {
                if !node.deleted {
                    out.push(node.value);
                }
            }
            if let Some(children) = self.children.get(&Some(id)) {
                stack.extend(children.iter().rev().cloned());
            }
        }
        out
    }

    fn contains(&self, id: &OpId) -> bool {
        self.nodes.contains_key(id)
    }
}

fn valid_insert_char(value: char) -> bool {
    if value == '\0' {
        return false;
    }
    if value.is_control() && value != '\n' && value != '\t' {
        return false;
    }
    true
}

fn validate_op(op: &Op) -> Result<(), CollabError> {
    match op {
        Op::Insert { id, after, value } => {
            if !valid_insert_char(*value) {
                return Err(CollabError::InvalidOp {
                    reason: "inserted character is not allowed",
                });
            }
            if let Some(anchor) = after {
                if anchor.counter == 0 || anchor.participant.as_str().is_empty() || id <= anchor {
                    return Err(CollabError::InvalidOp {
                        reason: "insert id must follow its anchor",
                    });
                }
            }
        }
        Op::Delete { id, target } => {
            if target.counter == 0 || target.participant.as_str().is_empty() || id <= target {
                return Err(CollabError::InvalidOp {
                    reason: "delete id must follow its target",
                });
            }
        }
    }
    Ok(())
}

/// In-memory collaborative session.
pub struct Session {
    session_id: String,
    participants: BTreeMap<ParticipantId, Participant>,
    doc: Document,
    revision: u64,
    presence: BTreeMap<ParticipantId, Presence>,
    conflicts: BTreeSet<Conflict>,
    offline: BTreeMap<ParticipantId, Vec<Op>>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("session_id", &self.session_id)
            .field("participants", &self.participants.len())
            .field("revision", &self.revision)
            .field("ops", &self.doc.ops.len())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Create an empty session.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::InvalidInput`] for a malformed session id.
    pub fn new(session_id: &str) -> Result<Self, CollabError> {
        if !valid_id(session_id) {
            return Err(CollabError::InvalidInput {
                field: "session_id",
            });
        }
        Ok(Self {
            session_id: session_id.to_owned(),
            participants: BTreeMap::new(),
            doc: Document::default(),
            revision: 0,
            presence: BTreeMap::new(),
            conflicts: BTreeSet::new(),
            offline: BTreeMap::new(),
        })
    }

    /// Session identifier.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Current document revision (number of applied operations).
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Register a participant.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::DuplicateParticipant`] or a limit error.
    pub fn add_participant(&mut self, participant: Participant) -> Result<(), CollabError> {
        if self.participants.len() >= MAX_PARTICIPANTS {
            return Err(CollabError::LimitExceeded {
                limit: MAX_PARTICIPANTS,
            });
        }
        if self.participants.contains_key(&participant.id) {
            return Err(CollabError::DuplicateParticipant);
        }
        self.participants
            .insert(participant.id.clone(), participant);
        Ok(())
    }

    /// Look up a participant.
    #[must_use]
    pub fn participant(&self, id: &ParticipantId) -> Option<&Participant> {
        self.participants.get(id)
    }

    /// Remove a participant. Only an owner may remove participants, and there
    /// must be an authorizing actor registered as owner.
    ///
    /// # Errors
    ///
    /// Returns authorization or not-found errors.
    pub fn remove_participant(
        &mut self,
        actor: &ParticipantId,
        target: &ParticipantId,
    ) -> Result<(), CollabError> {
        let actor = self
            .participants
            .get(actor)
            .ok_or(CollabError::UnknownParticipant)?;
        if !actor.role.can_manage() {
            return Err(CollabError::PermissionDenied);
        }
        if actor.id == *target {
            return Err(CollabError::PermissionDenied);
        }
        if self.participants.remove(target).is_none() {
            return Err(CollabError::UnknownParticipant);
        }
        self.presence.remove(target);
        self.offline.remove(target);
        Ok(())
    }

    fn require_editor(&self, participant: &ParticipantId) -> Result<Role, CollabError> {
        let registered = self
            .participants
            .get(participant)
            .ok_or(CollabError::UnknownParticipant)?;
        if !registered.role.can_edit() {
            return Err(CollabError::PermissionDenied);
        }
        Ok(registered.role)
    }

    /// Apply one operation with full validation and authorization.
    ///
    /// Applying an identical duplicate is idempotent and returns
    /// [`ApplyOutcome::Duplicate`] without advancing the revision.
    ///
    /// # Errors
    ///
    /// Returns authorization, validation, reference, reuse and limit errors.
    pub fn apply(&mut self, op: Op) -> Result<ApplyOutcome, CollabError> {
        validate_op(&op)?;
        let id = op.id().clone();
        self.require_editor(&id.participant)?;
        if let Some(existing) = self.doc.ops.get(&id) {
            if existing == &op {
                return Ok(ApplyOutcome::Duplicate);
            }
            return Err(CollabError::IdReuse);
        }
        if self.doc.ops.len() >= MAX_DOC_OPS {
            return Err(CollabError::LimitExceeded { limit: MAX_DOC_OPS });
        }
        let mut conflict = false;
        match &op {
            Op::Insert { id, after, value } => {
                if let Some(anchor) = after {
                    if !self.doc.contains(anchor) {
                        return Err(CollabError::MissingReference);
                    }
                }
                if self.doc.live_chars >= MAX_DOC_CHARS {
                    return Err(CollabError::LimitExceeded {
                        limit: MAX_DOC_CHARS,
                    });
                }
                // Concurrent inserts anchored at the same position converge by
                // order, but are recorded as semantic conflicts.
                if let Some(siblings) = self.doc.children.get(&after.clone()) {
                    for sibling in siblings {
                        if sibling.participant != id.participant {
                            let (first, second) = if sibling < id {
                                (sibling.clone(), id.clone())
                            } else {
                                (id.clone(), sibling.clone())
                            };
                            if self.conflicts.len() < MAX_CONFLICTS
                                && self.conflicts.insert(Conflict {
                                    anchor: after.clone(),
                                    first,
                                    second,
                                })
                            {
                                conflict = true;
                            }
                        }
                    }
                }
                self.doc.nodes.insert(
                    id.clone(),
                    Node {
                        value: *value,
                        deleted: false,
                    },
                );
                self.doc
                    .children
                    .entry(after.clone())
                    .or_default()
                    .insert(id.clone());
                self.doc.live_chars = self.doc.live_chars.saturating_add(1);
            }
            Op::Delete { id: _, target } => {
                let Some(node) = self.doc.nodes.get_mut(target) else {
                    return Err(CollabError::MissingReference);
                };
                if !node.deleted {
                    node.deleted = true;
                    self.doc.live_chars = self.doc.live_chars.saturating_sub(1);
                }
            }
        }
        self.doc.ops.insert(id, op);
        self.revision = self.revision.saturating_add(1);
        Ok(ApplyOutcome::Applied {
            revision: self.revision,
            conflict,
        })
    }

    /// Apply an operation only if the session revision matches `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::StaleRevision`] without mutating state when the
    /// precondition fails, plus any error from [`Session::apply`].
    pub fn apply_with_revision(
        &mut self,
        op: Op,
        expected: u64,
    ) -> Result<ApplyOutcome, CollabError> {
        if self.revision != expected {
            return Err(CollabError::StaleRevision {
                expected,
                actual: self.revision,
            });
        }
        self.apply(op)
    }

    /// Queue offline operations for a registered editor without applying them.
    ///
    /// The queue is bounded and preserved until a successful reconciliation.
    ///
    /// # Errors
    ///
    /// Returns authorization, spoofing, validation and limit errors.
    pub fn queue_offline(
        &mut self,
        participant: &ParticipantId,
        ops: Vec<Op>,
    ) -> Result<usize, CollabError> {
        self.require_editor(participant)?;
        let existing = self.offline.get(participant).map_or(0, Vec::len);
        let total = existing.saturating_add(ops.len());
        if total > MAX_BATCH_OPS {
            return Err(CollabError::LimitExceeded {
                limit: MAX_BATCH_OPS,
            });
        }
        for op in &ops {
            validate_op(op)?;
            if op.id().participant != *participant {
                return Err(CollabError::PermissionDenied);
            }
        }
        self.offline
            .entry(participant.clone())
            .or_default()
            .extend(ops);
        Ok(self.offline.get(participant).map_or(0, Vec::len))
    }

    /// Inspect buffered offline operations for a participant.
    #[must_use]
    pub fn buffered_ops(&self, participant: &ParticipantId) -> &[Op] {
        self.offline.get(participant).map_or(&[], Vec::as_slice)
    }

    /// Reconcile a participant's offline queue, optionally enforcing a revision
    /// precondition first.
    ///
    /// On failure, operations that were not applied (including the failing
    /// operation) remain buffered so unsaved edits are never silently lost.
    ///
    /// # Errors
    ///
    /// Returns stale revision, authorization, validation and limit errors.
    pub fn reconcile_offline(
        &mut self,
        participant: &ParticipantId,
        expected_revision: Option<u64>,
    ) -> Result<ReconcileOutcome, CollabError> {
        self.require_editor(participant)?;
        if let Some(expected) = expected_revision {
            if self.revision != expected {
                return Err(CollabError::StaleRevision {
                    expected,
                    actual: self.revision,
                });
            }
        }
        let pending = self.offline.get(participant).cloned().unwrap_or_default();
        let mut applied = 0usize;
        let mut duplicates = 0usize;
        let mut failed: Option<(usize, CollabError)> = None;
        for (index, op) in pending.iter().cloned().enumerate() {
            if op.id().participant != *participant {
                failed = Some((index, CollabError::PermissionDenied));
                break;
            }
            match self.apply(op) {
                Ok(ApplyOutcome::Applied { .. }) => applied += 1,
                Ok(ApplyOutcome::Duplicate) => duplicates += 1,
                Err(error) => {
                    failed = Some((index, error));
                    break;
                }
            }
        }
        if let Some((index, error)) = failed {
            let remaining: Vec<Op> = pending.into_iter().skip(index).collect();
            if remaining.is_empty() {
                self.offline.remove(participant);
            } else {
                self.offline.insert(participant.clone(), remaining);
            }
            return Err(error);
        }
        self.offline.remove(participant);
        Ok(ReconcileOutcome {
            applied,
            duplicates,
            revision: self.revision,
            conflicts: self.conflicts.len(),
        })
    }

    /// Export all operations in deterministic dependency order.
    #[must_use]
    pub fn export_ops(&self) -> Vec<Op> {
        self.doc.ops.values().cloned().collect()
    }

    /// Import operations in dependency order, skipping identical duplicates.
    ///
    /// Returns the number of newly applied operations. All operations still
    /// pass normal authorization checks.
    ///
    /// # Errors
    ///
    /// Returns the first authorization, validation or reference error.
    pub fn import_ops(&mut self, ops: &[Op]) -> Result<usize, CollabError> {
        if ops.len() > MAX_BATCH_OPS {
            return Err(CollabError::LimitExceeded {
                limit: MAX_BATCH_OPS,
            });
        }
        let mut sorted: Vec<Op> = ops.to_vec();
        sorted.sort_by(|left, right| left.id().cmp(right.id()));
        let mut applied = 0usize;
        for op in sorted {
            match self.apply(op)? {
                ApplyOutcome::Applied { .. } => applied += 1,
                ApplyOutcome::Duplicate => {}
            }
        }
        Ok(applied)
    }

    /// Current rendered text.
    #[must_use]
    pub fn text(&self) -> String {
        self.doc.text()
    }

    /// Revision-checked snapshot. When `expected` is `Some`, a mismatch returns
    /// [`CollabError::StaleRevision`] without producing a snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::StaleRevision`] when the precondition fails.
    pub fn snapshot(&self, expected: Option<u64>) -> Result<Snapshot, CollabError> {
        if let Some(expected) = expected {
            if self.revision != expected {
                return Err(CollabError::StaleRevision {
                    expected,
                    actual: self.revision,
                });
            }
        }
        Ok(Snapshot {
            revision: self.revision,
            text: self.text(),
        })
    }

    /// Number of recorded concurrent-edit conflicts.
    #[must_use]
    pub fn conflict_count(&self) -> usize {
        self.conflicts.len()
    }

    /// Recorded conflicts in deterministic order.
    pub fn conflicts(&self) -> impl Iterator<Item = &Conflict> {
        self.conflicts.iter()
    }

    /// Update a participant's presence cursor and liveness timestamp.
    ///
    /// Any registered participant (including viewers) may publish presence.
    ///
    /// # Errors
    ///
    /// Returns not-found or invalid cursor errors.
    pub fn update_presence(
        &mut self,
        participant: &ParticipantId,
        cursor: Option<OpId>,
        now_ms: u64,
    ) -> Result<(), CollabError> {
        let registered = self
            .participants
            .get(participant)
            .ok_or(CollabError::UnknownParticipant)?;
        if let Some(cursor) = &cursor {
            // A cursor at the document end may reference the most recent
            // character; unknown operation ids are rejected.
            if !self.doc.contains(cursor) {
                return Err(CollabError::MissingReference);
            }
        }
        self.presence.insert(
            participant.clone(),
            Presence {
                participant: participant.clone(),
                kind: registered.kind,
                cursor,
                last_seen_ms: now_ms,
            },
        );
        Ok(())
    }

    /// All presence records ordered by participant id.
    #[must_use]
    pub fn presence(&self) -> Vec<Presence> {
        self.presence.values().cloned().collect()
    }

    /// Presence records observed within `ttl_ms` of `now_ms`.
    #[must_use]
    pub fn active_presence(&self, now_ms: u64, ttl_ms: u64) -> Vec<Presence> {
        self.presence
            .values()
            .filter(|presence| {
                now_ms.saturating_sub(presence.last_seen_ms) <= ttl_ms
                    && presence.last_seen_ms <= now_ms.saturating_add(ttl_ms)
            })
            .cloned()
            .collect()
    }

    /// Remove a participant's presence (for example on disconnect) while
    /// keeping their edit rights and operations.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::UnknownParticipant`] for unregistered ids.
    pub fn clear_presence(&mut self, participant: &ParticipantId) -> Result<(), CollabError> {
        if !self.participants.contains_key(participant) {
            return Err(CollabError::UnknownParticipant);
        }
        self.presence.remove(participant);
        Ok(())
    }

    /// Serialize this session's participants and operations as JSON for
    /// transport. Presence and offline buffers are intentionally excluded.
    ///
    /// # Errors
    ///
    /// Returns [`CollabError::InvalidOp`] on serialization failure.
    pub fn to_sync_json(&self) -> Result<String, CollabError> {
        let payload = serde_json::json!({
            "session_id": self.session_id,
            "revision": self.revision,
            "participants": self.participants.values().collect::<Vec<_>>(),
            "ops": self.export_ops(),
        });
        serde_json::to_string(&payload).map_err(|_| CollabError::InvalidOp {
            reason: "serialization failed",
        })
    }

    /// Restore a fresh replica from JSON produced by [`Session::to_sync_json`].
    ///
    /// # Errors
    ///
    /// Returns structured errors for malformed payloads or invalid operations.
    pub fn from_sync_json(text: &str) -> Result<Self, CollabError> {
        if text.len() > 8 * 1024 * 1024 {
            return Err(CollabError::LimitExceeded {
                limit: 8 * 1024 * 1024,
            });
        }
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|_| CollabError::InvalidOp {
                reason: "sync payload is not valid JSON",
            })?;
        let session_id = value
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(CollabError::InvalidOp {
                reason: "missing session_id",
            })?;
        let mut session = Self::new(session_id)?;
        let participants: Vec<Participant> =
            serde_json::from_value(value.get("participants").cloned().ok_or(
                CollabError::InvalidOp {
                    reason: "missing participants",
                },
            )?)
            .map_err(|_| CollabError::InvalidOp {
                reason: "invalid participants",
            })?;
        for participant in participants {
            session.add_participant(participant)?;
        }
        let ops: Vec<Op> =
            serde_json::from_value(value.get("ops").cloned().ok_or(CollabError::InvalidOp {
                reason: "missing ops",
            })?)
            .map_err(|_| CollabError::InvalidOp {
                reason: "invalid ops",
            })?;
        if ops.len() > MAX_DOC_OPS {
            return Err(CollabError::LimitExceeded { limit: MAX_DOC_OPS });
        }
        session.import_ops(&ops)?;
        Ok(session)
    }
}

impl Serialize for Session {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error as _;
        let text = self.to_sync_json().map_err(S::Error::custom)?;
        serializer.serialize_str(&text)
    }
}

impl<'de> Deserialize<'de> for Session {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_sync_json(&text).map_err(D::Error::custom)
    }
}
