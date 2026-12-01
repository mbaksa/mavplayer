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
        if request.destination_outcome(paths)?.is_some() && request.outcome(paths)?.is_none() {
            request.notify_source(paths)?;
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
