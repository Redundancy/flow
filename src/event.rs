use std::path::PathBuf;
use std::sync::Arc;
use bytes::Bytes;
use vrl::value::Value;

/// File-level context shared by every event originating from one file.
///
/// `path_bytes` is allocated once when the file is discovered and then
/// refcount-cloned into each event that quotes its path — this avoids a
/// `to_string_lossy().into_owned()` on every single line.
#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub path: PathBuf,
    pub path_bytes: Bytes,
    pub size: u64,
}

impl FileMetadata {
    pub fn new(path: PathBuf, size: u64) -> Self {
        let path_bytes = Bytes::from(path.to_string_lossy().into_owned());
        Self { path, path_bytes, size }
    }
}

/// Payload of an event. Raw events carry a `Bytes` that is a refcount-
/// sharing handle: when backed by a memory-mapped file, slicing a line
/// out of it is a pure refcount bump; no bytes are copied. Structured
/// events are the output of a VRL transform and own their Value tree.
#[derive(Clone)]
pub enum EventData {
    Raw(Bytes),
    Structured(Value),
}

#[derive(Clone)]
pub struct Event {
    pub meta: Arc<FileMetadata>,
    pub line_number: usize,
    pub data: EventData,
}

impl Event {
    pub fn new_raw(meta: Arc<FileMetadata>, line: Bytes, line_number: usize) -> Self {
        Self {
            meta,
            line_number,
            data: EventData::Raw(line),
        }
    }
}

/// Events travel between stages in chunks so that the per-event overheads
/// (channel send/recv, VRL scratch-buffer setup, stats atomics) are
/// amortised over many events. Chunk size and channel depth are tunable
/// via the `FLOW_CHUNK_SIZE` and `FLOW_CHANNEL_DEPTH` env vars — see
/// [`crate::config`] for the defaults and their rationale.
pub type Chunk = Vec<Event>;
