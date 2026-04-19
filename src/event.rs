use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use memmap2::Mmap;

#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub path: PathBuf,
    pub size: u64,
}

/// The underlying memory of an event. Can be a memory-mapped file or a standard heap buffer.
#[derive(Clone)]
pub enum Payload {
    /// A memory-mapped file, shared across threads.
    Mmap(Arc<Mmap>),
    /// A heap-allocated buffer, used for tiny files where mmap overhead is too high.
    Buffer(Arc<Vec<u8>>),
}

impl Payload {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Payload::Mmap(m) => m,
            Payload::Buffer(b) => b.as_slice(),
        }
    }
}

use vrl::value::Value;

/// The data payload of an event in the pipeline.
#[derive(Clone)]
pub enum EventData {
    /// Raw unparsed bytes referencing a memory-mapped file or buffer.
    Raw {
        payload: Payload,
        range: Range<usize>,
    },
    /// Structured data output from a VRL transformation (e.g. parsed JSON).
    Structured(Value),
}

impl EventData {
    /// Attempts to borrow the data as a byte slice if it is raw or a string.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            EventData::Raw { payload, range } => Some(&payload.as_slice()[range.clone()]),
            EventData::Structured(Value::Bytes(b)) => Some(b.as_ref()),
            _ => None,
        }
    }
}

/// A pipeline event.
#[derive(Clone)]
pub struct Event {
    pub meta: Arc<FileMetadata>,
    pub line_number: usize,
    pub data: EventData,
}

impl Event {
    pub fn new_raw(meta: Arc<FileMetadata>, payload: Payload, range: Range<usize>, line_number: usize) -> Self {
        Self {
            meta,
            line_number,
            data: EventData::Raw { payload, range },
        }
    }
}
