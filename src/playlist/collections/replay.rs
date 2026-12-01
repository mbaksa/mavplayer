//! Durable remote history messages. Each caller must own the collection
//! whose side of the protocol it writes. Execution and crash recovery of
//! the actual mutation are separate from message delivery.
#![allow(dead_code)] // Dispatch is wired in the following subphases.

use super::storage::{create_dir_all_durable, sync_directory, sync_existing_receipt, write_atomic};
use super::{CollectionId, CollectionPaths, PlaylistId};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReplayKind {
    PlaylistCopy,
    ItemCopy,
    PlaylistMove,
    ItemMove,
    Restore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReplayRequest {
    version: u32,
    pub attempt: Uuid,
    pub sequence: u64,
    pub redo: bool,
    pub source: CollectionId,
    pub destination: CollectionId,
    pub playlist: PlaylistId,
    pub kind: ReplayKind,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReplayOutcome {
    Committed(Vec<u8>),
    Rejected(String),
}

/// Destination-side state; recovery is deliberately not a final outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplayState {
    Pending,
    RecoveryRequired,
    Committed,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    request: ReplayRequest,
    outcome: ReplayOutcome,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

// Only the respective collection owner may publish each message. Repeated
// delivery is allowed, but an existing attempt cannot change its contents.
fn persist(root: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("Missing replay directory"))?;
    if !root.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "Replay collection does not exist"));
    }
    create_dir_all_durable(parent)?;
    sync_directory(root)?;
    match read_optional(path)? {
        Some(existing) if existing == bytes => sync_directory(parent),
        Some(_) => Err(invalid("Replay attempt already exists with different contents")),
        None => write_atomic(path, bytes),
    }
}

impl ReplayRequest {
    pub(crate) fn new(
        attempt: Uuid,
        sequence: u64,
        redo: bool,
        source: CollectionId,
        destination: CollectionId,
        playlist: PlaylistId,
        kind: ReplayKind,
        payload: Vec<u8>,
    ) -> io::Result<Self> {
        let request = Self { version: 1, attempt, sequence, redo, source, destination, playlist, kind, payload };
        request.validate()?;
        Ok(request)
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != 1
            || self.attempt.is_nil()
            || self.source == self.destination
            || self.source.0.is_nil()
            || self.destination.0.is_nil()
            || self.playlist.0.is_nil()
        {
            return Err(invalid("Invalid remote history request"));
        }
        Ok(())
    }

    fn message_path(&self, paths: &CollectionPaths, inbound: bool) -> PathBuf {
        paths
            .collection_dir(if inbound { self.destination } else { self.source })
            .join(if inbound { "inbox" } else { "outbox" })
            .join(format!("{}.history-replay", self.attempt))
    }

    /// Source owner: record intent before publishing to the destination.
    pub(crate) fn publish(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        persist(&paths.collection_dir(self.source), &self.message_path(paths, false), &bytes)?;
        persist(&paths.collection_dir(self.destination), &self.message_path(paths, true), &bytes)
    }

    fn verify_intent(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if fs::read(self.message_path(paths, false))? != bytes || fs::read(self.message_path(paths, true))? != bytes {
            return Err(invalid("Remote history request does not match source intent"));
        }
        Ok(())
    }

    /// A claim is evidence of a possibly executed mutation, not permission to retry.
    pub(crate) fn execution_started(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.verify_intent(paths)?;
        let path = self.message_path(paths, true).with_extension("history-started");
        match read_optional(&path)? {
            None => Ok(false),
            Some(bytes) if bytes == serde_json::to_vec(self)? => Ok(true),
            Some(_) => Err(invalid("Remote history claim does not match request")),
        }
    }

    pub(crate) fn destination_state(&self, paths: &CollectionPaths) -> io::Result<ReplayState> {
        self.verify_intent(paths)?;
        match self.destination_outcome(paths)? {
            Some(ReplayOutcome::Committed(_)) => Ok(ReplayState::Committed),
            Some(ReplayOutcome::Rejected(_)) => Ok(ReplayState::Rejected),
            None if self.execution_started(paths)? => Ok(ReplayState::RecoveryRequired),
            None => Ok(ReplayState::Pending),
        }
    }

    /// Destination owner: reserve an execution before any mutation. An
    /// unresolved reservation must be recovered, never executed a second time.
    pub(crate) fn claim_execution(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.verify_intent(paths)?;
        let path = self.message_path(paths, true).with_extension("history-started");
        if self.execution_started(paths)? || self.destination_outcome(paths)?.is_some() {
            return Ok(false);
        }
        persist(&paths.collection_dir(self.destination), &path, &serde_json::to_vec(self)?)?;
        Ok(true)
    }

    /// Source-side preparation is independent of the destination claim.
    /// A started marker permits recovery of a write whose result was not yet
    /// published; a ready marker proves the source has reinstated the record.
    pub(crate) fn restore_source_started(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.restore_source_marker(paths, "history-restore-started")
    }

    pub(crate) fn restore_source_ready(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.restore_source_marker(paths, "history-restore-ready")
    }

    fn restore_source_marker(&self, paths: &CollectionPaths, extension: &str) -> io::Result<bool> {
        self.verify_intent(paths)?;
        if self.kind != ReplayKind::Restore || self.redo {
            return Err(invalid("Invalid Restore Undo request"));
        }
        match read_optional(&self.message_path(paths, false).with_extension(extension))? {
            None => Ok(false),
            Some(bytes) if bytes == serde_json::to_vec(self)? => Ok(true),
            Some(_) => Err(invalid("Restore Undo source marker does not match request")),
        }
    }

    pub(crate) fn mark_restore_source_started(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.restore_source_started(paths)?;
        if !self.execution_started(paths)? || self.destination_outcome(paths)?.is_some() {
            return Err(invalid("Restore Undo has no outstanding destination claim"));
        }
        persist(
            &paths.collection_dir(self.source),
            &self.message_path(paths, false).with_extension("history-restore-started"),
            &serde_json::to_vec(self)?,
        )
    }

    pub(crate) fn mark_restore_source_ready(&self, paths: &CollectionPaths) -> io::Result<()> {
        if !self.restore_source_started(paths)?
            || !self.execution_started(paths)?
            || self.destination_outcome(paths)?.is_some()
        {
            return Err(invalid("Restore Undo source preparation is unavailable"));
        }
        persist(
            &paths.collection_dir(self.source),
            &self.message_path(paths, false).with_extension("history-restore-ready"),
            &serde_json::to_vec(self)?,
        )
    }

    /// Destination owner: persist the exact removal plan before allowing
    /// the source to reinstate its trash record. This plan is immutable.
    pub(crate) fn persist_restore_destination_plan(
        &self,
        paths: &CollectionPaths,
        plan: &super::trash::RemoteRestoreUndoPlan,
    ) -> io::Result<()> {
        self.verify_intent(paths)?;
        if self.kind != ReplayKind::Restore
            || self.redo
            || self.execution_started(paths)?
            || self.destination_outcome(paths)?.is_some()
        {
            return Err(invalid("Restore Undo destination plan cannot be changed"));
        }
        persist(
            &paths.collection_dir(self.destination),
            &self.message_path(paths, true).with_extension("history-restore-plan"),
            &serde_json::to_vec(&(self, plan))?,
        )
    }

    pub(crate) fn restore_destination_plan(
        &self,
        paths: &CollectionPaths,
    ) -> io::Result<Option<super::trash::RemoteRestoreUndoPlan>> {
        self.verify_intent(paths)?;
        if self.kind != ReplayKind::Restore || self.redo {
            return Err(invalid("Invalid Restore Undo destination plan request"));
        }
        let path = self.message_path(paths, true).with_extension("history-restore-plan");
        let Some(bytes) = read_optional(&path)? else { return Ok(None) };
        let (request, plan): (Self, super::trash::RemoteRestoreUndoPlan) = serde_json::from_slice(&bytes)?;
        if request != *self {
            return Err(invalid("Restore Undo destination plan does not match request"));
        }
        Ok(Some(plan))
    }

    fn read_receipt(&self, path: &Path) -> io::Result<Option<ReplayOutcome>> {
        let Some(bytes) = read_optional(path)? else { return Ok(None) };
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        if receipt.request != *self {
            return Err(invalid("Remote history receipt does not match request"));
        }
        Ok(Some(receipt.outcome))
    }

    /// Destination owner: persist the final outcome only after the actual
    /// operation is known to have committed or definitively been rejected.
    pub(crate) fn finish(&self, paths: &CollectionPaths, outcome: ReplayOutcome) -> io::Result<()> {
        self.persist_outcome(paths, outcome)?;
        self.notify_source(paths)
    }

    /// Record the result before removing the operation-specific recovery journal.
    pub(crate) fn persist_outcome(&self, paths: &CollectionPaths, outcome: ReplayOutcome) -> io::Result<()> {
        self.verify_intent(paths)?;
        let receipt = Receipt { request: self.clone(), outcome };
        persist(
            &paths.collection_dir(self.destination),
            &self.message_path(paths, true).with_extension("history-result"),
            &serde_json::to_vec(&receipt)?,
        )
    }

    /// Destination owner: retry notification without executing the operation again.
    pub(crate) fn notify_source(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.verify_intent(paths)?;
        let outcome = self.destination_outcome(paths)?.ok_or_else(|| invalid("Missing remote history result"))?;
        sync_existing_receipt(&self.message_path(paths, true).with_extension("history-result"))?;
        let bytes = serde_json::to_vec(&Receipt { request: self.clone(), outcome })?;
        persist(
            &paths.collection_dir(self.source),
            &self.message_path(paths, false).with_extension("history-ack"),
            &bytes,
        )
    }

    pub(crate) fn destination_outcome(&self, paths: &CollectionPaths) -> io::Result<Option<ReplayOutcome>> {
        self.read_receipt(&self.message_path(paths, true).with_extension("history-result"))
    }

    /// Source owner: accept only a matching durable destination result.
    pub(crate) fn outcome(&self, paths: &CollectionPaths) -> io::Result<Option<ReplayOutcome>> {
        let Some(outcome) = self.read_receipt(&self.message_path(paths, false).with_extension("history-ack"))? else {
            return Ok(None);
        };
        self.verify_intent(paths)?;
        if self.destination_outcome(paths)?.as_ref() != Some(&outcome) {
            return Err(invalid("Remote history acknowledgement does not match destination result"));
        }
        Ok(Some(outcome))
    }
}

/// Read only the reserved attempt; unrelated historical requests cannot
/// prevent confirmation of this operation.
pub(crate) fn source_request(
    paths: &CollectionPaths,
    source: CollectionId,
    attempt: Uuid,
) -> io::Result<Option<ReplayRequest>> {
    let path = paths.collection_dir(source).join("outbox").join(format!("{attempt}.history-replay"));
    let Some(bytes) = read_optional(&path)? else { return Ok(None) };
    let request: ReplayRequest = serde_json::from_slice(&bytes)?;
    request.validate()?;
    if request.source != source || request.attempt != attempt {
        return Err(invalid("Remote history request does not match reserved attempt"));
    }
    Ok(Some(request))
}

/// Enumerate requests for recovery/publication or destination dispatch.
/// Completed requests are retained; dispatch must check destination_outcome
/// and retry notification instead of executing them again.
pub(crate) fn requests(
    paths: &CollectionPaths,
    collection: CollectionId,
    inbound: bool,
) -> io::Result<Vec<ReplayRequest>> {
    let root = paths.collection_dir(collection).join(if inbound { "inbox" } else { "outbox" });
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut result = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("history-replay") || !entry.file_type()?.is_file() {
            continue;
        }
        let request: ReplayRequest = serde_json::from_slice(&fs::read(&path)?)?;
        request.validate()?;
        if request.message_path(paths, inbound) != path
            || collection != (if inbound { request.destination } else { request.source })
        {
            return Err(invalid("Remote history request stored in wrong collection"));
        }
        result.push(request);
    }
    result.sort_by_key(|request| request.attempt);
    Ok(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplayInventoryState {
    Pending,
    RecoveryRequired,
    AwaitingAck,
    Committed,
    Rejected,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReplayInventoryRow {
    pub attempt: Uuid,
    pub source: CollectionId,
    pub destination: CollectionId,
    pub playlist: PlaylistId,
    pub kind: ReplayKind,
    pub redo: bool,
    pub state: ReplayInventoryState,
    pub reason: Option<String>,
}

/// Read-only accounting of local replay evidence. Counts are per collection
/// side, not globally unique attempts. Logical file lengths are not allocated
/// disk blocks. This snapshot must never authorize deletion.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReplayInventory {
    pub pending: usize,
    pub recovery_required: usize,
    pub awaiting_ack: usize,
    pub committed: usize,
    pub rejected: usize,
    pub files: usize,
    pub bytes: u64,
    pub rows: Vec<ReplayInventoryRow>,
}

pub(crate) fn inventory(paths: &CollectionPaths, collection: CollectionId) -> io::Result<ReplayInventory> {
    let mut result = ReplayInventory::default();
    for inbound in [false, true] {
        for request in requests(paths, collection, inbound)? {
            let path = request.message_path(paths, inbound);
            let extensions: &[&str] = if inbound {
                &["history-replay", "history-result", "history-started", "history-restore-plan"]
            } else {
                &["history-replay", "history-ack", "history-restore-started", "history-restore-ready"]
            };
            for extension in extensions {
                match fs::symlink_metadata(path.with_extension(extension)) {
                    Ok(metadata) if metadata.is_file() => {
                        result.files += 1;
                        result.bytes = result
                            .bytes
                            .checked_add(metadata.len())
                            .ok_or_else(|| invalid("Replay inventory size overflow"))?;
                    }
                    Ok(_) => return Err(invalid("Replay evidence is not a regular file")),
                    Err(err) if err.kind() == io::ErrorKind::NotFound && *extension != "history-replay" => {}
                    Err(err) => return Err(err),
                }
            }
            use ReplayInventoryState as State;
            let (state, reason) = match request.outcome(paths)? {
                Some(ReplayOutcome::Committed(_)) => (State::Committed, None),
                Some(ReplayOutcome::Rejected(reason)) => (State::Rejected, Some(reason)),
                None => {
                    // A source intent may legitimately precede inbound publication.
                    if !inbound && read_optional(&request.message_path(paths, true))?.is_none() {
                        if request.destination_outcome(paths)?.is_some()
                            || read_optional(&request.message_path(paths, true).with_extension("history-started"))?
                                .is_some()
                        {
                            return Err(invalid("Replay evidence exists without destination intent"));
                        }
                        (State::Pending, None)
                    } else {
                        match request.destination_state(paths)? {
                            ReplayState::Pending => (State::Pending, None),
                            ReplayState::RecoveryRequired => (State::RecoveryRequired, None),
                            ReplayState::Committed | ReplayState::Rejected => {
                                let reason = match request.destination_outcome(paths)? {
                                    Some(ReplayOutcome::Rejected(reason)) => Some(reason),
                                    _ => None,
                                };
                                (State::AwaitingAck, reason)
                            }
                        }
                    }
                }
            };
            match state {
                State::Pending => result.pending += 1,
                State::RecoveryRequired => result.recovery_required += 1,
                State::AwaitingAck => result.awaiting_ack += 1,
                State::Committed => result.committed += 1,
                State::Rejected => result.rejected += 1,
            }
            result.rows.push(ReplayInventoryRow {
                attempt: request.attempt,
                source: request.source,
                destination: request.destination,
                playlist: request.playlist,
                kind: request.kind,
                redo: request.redo,
                state,
                reason,
            });
        }
    }
    Ok(result)
}

// Presentation-only dismissal. Protocol receipts remain authoritative.
fn dismissal_path(paths: &CollectionPaths, collection: CollectionId, attempt: Uuid) -> PathBuf {
    paths.collection_dir(collection).join("transaction-history-hidden").join(attempt.to_string())
}

pub(crate) fn visible_inventory(paths: &CollectionPaths, collection: CollectionId) -> io::Result<ReplayInventory> {
    let mut summary = inventory(paths, collection)?;
    let mut rows = Vec::new();
    for row in summary.rows.drain(..) {
        if matches!(row.state, ReplayInventoryState::Committed | ReplayInventoryState::Rejected)
            && read_optional(&dismissal_path(paths, collection, row.attempt))?.as_deref() == Some(b"hidden")
        {
            match row.state {
                ReplayInventoryState::Committed => summary.committed -= 1,
                ReplayInventoryState::Rejected => summary.rejected -= 1,
                _ => unreachable!(),
            }
        } else {
            rows.push(row);
        }
    }
    summary.rows = rows;
    Ok(summary)
}

pub(crate) fn dismiss_history(
    paths: &CollectionPaths,
    collection: CollectionId,
    attempt: Option<Uuid>,
) -> io::Result<usize> {
    let summary = visible_inventory(paths, collection)?;
    let mut count = 0;
    for row in summary.rows {
        if attempt.is_some_and(|id| id != row.attempt)
            || !matches!(row.state, ReplayInventoryState::Committed | ReplayInventoryState::Rejected)
        {
            continue;
        }
        write_atomic(&dismissal_path(paths, collection, row.attempt), b"hidden")?;
        count += 1;
    }
    Ok(count)
}

/// Hide only confirmed outcomes old enough on both sides. Retain all evidence.
pub(super) fn expire_history(
    paths: &CollectionPaths,
    collection: CollectionId,
    now: std::time::SystemTime,
    days: u16,
) -> io::Result<usize> {
    use super::transaction_history::{expired, terminal_time};
    let mut count = 0;
    for row in visible_inventory(paths, collection)?.rows {
        if !matches!(row.state, ReplayInventoryState::Committed | ReplayInventoryState::Rejected) {
            continue;
        }
        let ack = paths.collection_dir(row.source).join("outbox").join(format!("{}.history-ack", row.attempt));
        let result =
            paths.collection_dir(row.destination).join("inbox").join(format!("{}.history-result", row.attempt));
        if expired(terminal_time(&[&ack, &result]), now, days) {
            write_atomic(&dismissal_path(paths, collection, row.attempt), b"hidden")?;
            count += 1;
        }
    }
    Ok(count)
}

/// Protect the exact trash records needed by unresolved playlist and item copy replays.
/// The destination owner calls this before destructive trash operations.
pub(crate) fn protected_copy_deletions(
    paths: &CollectionPaths,
    collection: CollectionId,
    except: Option<Uuid>,
) -> io::Result<std::collections::HashSet<Uuid>> {
    let mut ids = std::collections::HashSet::new();
    for request in requests(paths, collection, true)? {
        if !matches!(request.kind, ReplayKind::PlaylistCopy | ReplayKind::ItemCopy)
            || except == Some(request.attempt)
            || request.destination_state(paths)? != ReplayState::RecoveryRequired
        {
            continue;
        }
        let deletion = match request.kind {
            ReplayKind::PlaylistCopy => {
                serde_json::from_slice::<(super::inbox::CopyResult, Option<Uuid>)>(&request.payload)?.1
            }
            ReplayKind::ItemCopy => {
                serde_json::from_slice::<(super::inbox::ItemCopyResult, Option<Uuid>)>(&request.payload)?.1
            }
            _ => continue,
        };
        ids.insert(if request.redo {
            deletion.ok_or_else(|| invalid("Missing remote Redo deletion"))?
        } else {
            request.attempt
        });
    }
    // The original deletion (including any remaining subset) belongs to
    // the source owner. Protect it even before the destination claims Undo.
    for request in requests(paths, collection, false)? {
        if request.kind != ReplayKind::Restore
            || request.redo
            || except == Some(request.attempt)
            || request.destination_outcome(paths)?.is_some()
        {
            continue;
        }
        let result: crate::playlist::session::CrossRestoreResult = serde_json::from_slice(&request.payload)?;
        if result.original.collection != collection
            || result.destination != request.destination
            || result.after.id != request.playlist
        {
            return Err(invalid("Invalid Restore Undo source record"));
        }
        ids.insert(result.original.id);
    }
    Ok(ids)
}

/// Reconcile transport only. Unhandled inbound requests remain pending until
/// an operation-specific dispatcher is available; never fabricate a result.
pub(crate) fn poll_transport(paths: &CollectionPaths, collection: CollectionId) -> io::Result<bool> {
    let mut retry = false;
    for request in requests(paths, collection, false)? {
        if request.outcome(paths)?.is_some() {
            continue;
        }
        // Avoid generating watcher events for an already delivered request.
        if read_optional(&request.message_path(paths, true))?.is_none() {
            request.publish(paths)?;
        } else {
            request.verify_intent(paths)?;
        }
        retry = true;
    }
    for request in requests(paths, collection, true)? {
        request.verify_intent(paths)?;
        if let Some(result) = request.destination_outcome(paths)? {
            // Both intents were verified above. Reuse this result instead of
            // outcome(), which would read both intents and the result again.
            let ack = request.read_receipt(&request.message_path(paths, false).with_extension("history-ack"))?;
            match ack {
                Some(ack) if ack == result => {}
                Some(_) => return Err(invalid("Remote history acknowledgement does not match destination result")),
                None => request.notify_source(paths)?,
            }
        }
    }
    Ok(retry)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn remote_replay_inventory_is_read_only() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-inventory-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            false,
            source,
            destination,
            PlaylistId::new(),
            ReplayKind::PlaylistCopy,
            vec![1],
        )
        .unwrap();
        assert_eq!(inventory(&paths, source).unwrap(), ReplayInventory::default());
        request.publish(&paths).unwrap();
        assert_eq!(inventory(&paths, source).unwrap().pending, 1);
        assert_eq!(inventory(&paths, destination).unwrap().pending, 1);
        assert!(request.claim_execution(&paths).unwrap());
        assert_eq!(inventory(&paths, source).unwrap().recovery_required, 1);
        request.persist_outcome(&paths, ReplayOutcome::Committed(vec![2])).unwrap();
        assert_eq!(inventory(&paths, destination).unwrap().awaiting_ack, 1);
        request.notify_source(&paths).unwrap();
        let source_inventory = inventory(&paths, source).unwrap();
        assert_eq!(source_inventory.committed, 1);
        assert_eq!(source_inventory.rows.len(), 1);
        let row = &source_inventory.rows[0];
        assert_eq!(row.attempt, request.attempt);
        assert_eq!(row.source, source);
        assert_eq!(row.destination, destination);
        assert_eq!(row.playlist, request.playlist);
        assert_eq!(row.kind, ReplayKind::PlaylistCopy);
        assert!(!row.redo);
        assert_eq!(row.state, ReplayInventoryState::Committed);
        assert_eq!(row.reason, None);
        assert_eq!(source_inventory.files, 2);
        assert_eq!(
            source_inventory.bytes,
            fs::metadata(request.message_path(&paths, false)).unwrap().len()
                + fs::metadata(request.message_path(&paths, false).with_extension("history-ack")).unwrap().len()
        );
        let destination_inventory = inventory(&paths, destination).unwrap();
        assert_eq!(destination_inventory.committed, 1);
        assert_eq!(destination_inventory.files, 3);
        assert_eq!(inventory(&paths, source).unwrap(), source_inventory);
        assert_eq!(inventory(&paths, destination).unwrap(), destination_inventory);
        fs::write(request.message_path(&paths, false).with_extension("history-ack"), b"invalid").unwrap();
        assert!(inventory(&paths, source).is_err());
        assert_eq!(fs::read(request.message_path(&paths, false).with_extension("history-ack")).unwrap(), b"invalid");
    }

    #[test]
    fn transaction_history_retention_preserves_replay_evidence() {
        use super::super::transaction_history::expire_history;
        use std::time::{Duration, SystemTime};
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-expiry-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            false,
            source,
            destination,
            PlaylistId::new(),
            ReplayKind::PlaylistCopy,
            vec![1],
        )
        .unwrap();
        request.publish(&paths).unwrap();
        let later = SystemTime::now() + Duration::from_secs(31 * 86_400);
        assert_eq!(expire_history(&paths, source, later).unwrap(), 0);
        assert!(request.claim_execution(&paths).unwrap());
        request.persist_outcome(&paths, ReplayOutcome::Committed(vec![2])).unwrap();
        assert_eq!(expire_history(&paths, destination, later).unwrap(), 0);
        request.notify_source(&paths).unwrap();
        let evidence = inventory(&paths, source).unwrap();
        assert_eq!(expire_history(&paths, source, later).unwrap(), 1);
        assert_eq!(expire_history(&paths, source, later).unwrap(), 0);
        assert_eq!(visible_inventory(&paths, source).unwrap().committed, 0);
        assert_eq!(visible_inventory(&paths, destination).unwrap().committed, 1);
        assert_eq!(inventory(&paths, source).unwrap(), evidence);
        assert_eq!(request.outcome(&paths).unwrap(), Some(ReplayOutcome::Committed(vec![2])));
    }

    #[test]
    fn remote_replay_dismiss_history_preserves_evidence() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-dismiss-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            false,
            source,
            destination,
            PlaylistId::new(),
            ReplayKind::PlaylistCopy,
            vec![1],
        )
        .unwrap();
        request.publish(&paths).unwrap();
        assert_eq!(dismiss_history(&paths, source, None).unwrap(), 0);
        assert!(request.claim_execution(&paths).unwrap());
        request.persist_outcome(&paths, ReplayOutcome::Committed(vec![2])).unwrap();
        assert_eq!(dismiss_history(&paths, source, None).unwrap(), 0);
        request.notify_source(&paths).unwrap();
        let evidence = inventory(&paths, source).unwrap();
        assert_eq!(dismiss_history(&paths, source, Some(request.attempt)).unwrap(), 1);
        assert_eq!(visible_inventory(&paths, source).unwrap().committed, 0);
        assert_eq!(inventory(&paths, source).unwrap(), evidence);
        assert_eq!(visible_inventory(&paths, destination).unwrap().committed, 1);
        assert_eq!(dismiss_history(&paths, source, None).unwrap(), 0);
        assert_eq!(request.outcome(&paths).unwrap(), Some(ReplayOutcome::Committed(vec![2])));
    }

    #[test]
    fn remote_replay_inventory_reports_rejection_reason() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-detail-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            true,
            source,
            destination,
            PlaylistId::new(),
            ReplayKind::ItemMove,
            vec![1],
        )
        .unwrap();
        request.publish(&paths).unwrap();
        request.persist_outcome(&paths, ReplayOutcome::Rejected("Playlist changed".into())).unwrap();
        for collection in [source, destination] {
            let summary = inventory(&paths, collection).unwrap();
            assert_eq!(summary.awaiting_ack, 1);
            assert_eq!(summary.rows[0].state, ReplayInventoryState::AwaitingAck);
            assert_eq!(summary.rows[0].reason.as_deref(), Some("Playlist changed"));
            assert!(summary.rows[0].redo);
        }
        request.notify_source(&paths).unwrap();
        for collection in [source, destination] {
            let summary = inventory(&paths, collection).unwrap();
            assert_eq!(summary.rejected, 1);
            assert_eq!(summary.rows[0].state, ReplayInventoryState::Rejected);
            assert_eq!(summary.rows[0].reason.as_deref(), Some("Playlist changed"));
        }
    }

    #[test]
    fn remote_replay_transport_poll_recovers_delivery_without_execution() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-poll-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            false,
            source,
            destination,
            PlaylistId::new(),
            ReplayKind::PlaylistCopy,
            vec![1],
        )
        .unwrap();
        request.publish(&paths).unwrap();
        fs::remove_file(request.message_path(&paths, true)).unwrap();
        assert!(poll_transport(&paths, source).unwrap());
        assert!(!poll_transport(&paths, destination).unwrap());
        assert_eq!(request.destination_outcome(&paths).unwrap(), None);
        let outcome = ReplayOutcome::Committed(vec![2]);
        request.finish(&paths, outcome.clone()).unwrap();
        fs::remove_file(request.message_path(&paths, false).with_extension("history-ack")).unwrap();
        assert!(!poll_transport(&paths, destination).unwrap());
        assert_eq!(request.outcome(&paths).unwrap(), Some(outcome));
        assert!(!poll_transport(&paths, source).unwrap());
        assert!(!poll_transport(&paths, destination).unwrap());
    }

    #[test]
    fn remote_replay_transport_terminal_poll_checks_both_intents_and_ack() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-terminal-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        for outcome in [ReplayOutcome::Committed(vec![2]), ReplayOutcome::Rejected("conflict".into())] {
            let request = ReplayRequest::new(
                Uuid::new_v4(),
                42,
                false,
                source,
                destination,
                PlaylistId::new(),
                ReplayKind::PlaylistCopy,
                vec![1],
            )
            .unwrap();
            request.publish(&paths).unwrap();
            request.finish(&paths, outcome.clone()).unwrap();
            let intent_path = request.message_path(&paths, false);
            let ack_path = intent_path.with_extension("history-ack");
            let result_path = request.message_path(&paths, true).with_extension("history-result");
            let intent = fs::read(&intent_path).unwrap();
            let ack = fs::read(&ack_path).unwrap();
            let result = fs::read(&result_path).unwrap();
            for _ in 0..3 {
                assert!(!poll_transport(&paths, destination).unwrap());
                assert_eq!(fs::read(&intent_path).unwrap(), intent);
                assert_eq!(fs::read(&ack_path).unwrap(), ack);
                assert_eq!(fs::read(&result_path).unwrap(), result);
            }
            // Missing acknowledgement still triggers notification.
            fs::remove_file(&ack_path).unwrap();
            assert!(!poll_transport(&paths, destination).unwrap());
            assert_eq!(request.outcome(&paths).unwrap(), Some(outcome));
            // A well-formed but conflicting outcome must not be overwritten.
            let conflicting =
                serde_json::to_vec(&Receipt { request: request.clone(), outcome: ReplayOutcome::Committed(vec![99]) })
                    .unwrap();
            fs::write(&ack_path, &conflicting).unwrap();
            assert!(poll_transport(&paths, destination).is_err());
            assert_eq!(fs::read(&ack_path).unwrap(), conflicting);
            fs::write(&ack_path, &ack).unwrap();
            // Even a completed attempt requires matching intents.
            fs::write(&intent_path, b"invalid").unwrap();
            assert!(poll_transport(&paths, destination).is_err());
            fs::write(&intent_path, &intent).unwrap();
            assert!(!poll_transport(&paths, destination).unwrap());
        }
    }

    #[test]
    fn remote_replay_transport_retries_publication_and_notification() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-replay-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(source)).unwrap();
        fs::create_dir_all(paths.collection_dir(destination)).unwrap();
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            false,
            source,
            destination,
            PlaylistId::new(),
            ReplayKind::PlaylistCopy,
            vec![1, 2],
        )
        .unwrap();
        request.publish(&paths).unwrap();
        fs::remove_file(request.message_path(&paths, true)).unwrap();
        assert_eq!(requests(&paths, source, false).unwrap(), vec![request.clone()]);
        request.publish(&paths).unwrap();
        assert_eq!(requests(&paths, destination, true).unwrap(), vec![request.clone()]);
        assert_eq!(request.outcome(&paths).unwrap(), None);
        let committed = ReplayOutcome::Committed(vec![3]);
        request.finish(&paths, committed.clone()).unwrap();
        fs::remove_file(request.message_path(&paths, false).with_extension("history-ack")).unwrap();
        assert_eq!(request.outcome(&paths).unwrap(), None);
        assert_eq!(request.destination_outcome(&paths).unwrap(), Some(committed.clone()));
        request.notify_source(&paths).unwrap();
        request.notify_source(&paths).unwrap();
        assert_eq!(request.outcome(&paths).unwrap(), Some(committed.clone()));
        assert!(request.finish(&paths, ReplayOutcome::Rejected("conflict".into())).is_err());
        let mut changed = request.clone();
        changed.payload.push(9);
        assert!(changed.publish(&paths).is_err());
        assert_eq!(request.outcome(&paths).unwrap(), Some(committed));
    }
}
