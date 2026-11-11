//! Binary encoding of the records kept in the store.

use crate::state::{Kind, State};

const SET_MAGIC: &[u8; 8] = b"LRSET01\n";
const TRACE_MAGIC: &[u8; 8] = b"LRTRC01\n";
const ZSTD_LEVEL: i32 = 3;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: Vec<u8>,
    pub state: State,
}

/// One successful run of one spec file: what it consulted and what it
/// reported.
#[derive(Debug, PartialEq)]
pub struct TraceRecord {
    /// Hash of the prelude set, stored separately under `sets/`.
    pub prelude: [u8; 32],
    pub label: Vec<u8>,
    /// Seconds since the epoch.
    pub created: u64,
    pub entries: Vec<Entry>,
    /// Opaque to the supervisor: the runner's serialised reporter events.
    pub result: Vec<u8>,
}

pub fn encode_set(entries: &[Entry]) -> Vec<u8> {
    let mut body = Vec::new();
    put_entries(&mut body, entries);
    seal(SET_MAGIC, &body)
}

pub fn decode_set(bytes: &[u8]) -> Option<Vec<Entry>> {
    let body = unseal(SET_MAGIC, bytes)?;
    let mut r = &body[..];
    let entries = take_entries(&mut r)?;
    r.is_empty().then_some(entries)
}

impl TraceRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&self.prelude);
        put_bytes(&mut body, &self.label);
        body.extend_from_slice(&self.created.to_le_bytes());
        put_entries(&mut body, &self.entries);
        put_bytes(&mut body, &self.result);
        seal(TRACE_MAGIC, &body)
    }

    pub fn decode(bytes: &[u8]) -> Option<TraceRecord> {
        let body = unseal(TRACE_MAGIC, bytes)?;
        let mut r = &body[..];
        let prelude = take(&mut r, 32)?.try_into().ok()?;
        let label = take_bytes(&mut r)?;
        let created = u64::from_le_bytes(take(&mut r, 8)?.try_into().ok()?);
        let entries = take_entries(&mut r)?;
        let result = take_bytes(&mut r)?;
        r.is_empty().then_some(TraceRecord { prelude, label, created, entries, result })
    }
}

fn seal(magic: &[u8; 8], body: &[u8]) -> Vec<u8> {
    let mut out = magic.to_vec();
    out.extend(zstd::encode_all(body, ZSTD_LEVEL).expect("compressing to memory cannot fail"));
    out
}

fn unseal(magic: &[u8; 8], bytes: &[u8]) -> Option<Vec<u8>> {
    zstd::decode_all(bytes.strip_prefix(magic.as_slice())?).ok()
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_entries(out: &mut Vec<u8>, entries: &[Entry]) {
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for e in entries {
        put_bytes(out, &e.path);
        out.push(e.state.kind.tag());
        out.extend_from_slice(&e.state.digest);
    }
}

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if r.len() < n {
        return None;
    }
    let (head, tail) = r.split_at(n);
    *r = tail;
    Some(head)
}

fn take_len(r: &mut &[u8]) -> Option<usize> {
    let n = u64::from_le_bytes(take(r, 8)?.try_into().ok()?);
    // A length can never exceed what is left to read.
    (n <= r.len() as u64).then_some(n as usize)
}

fn take_bytes(r: &mut &[u8]) -> Option<Vec<u8>> {
    let n = take_len(r)?;
    Some(take(r, n)?.to_vec())
}

fn take_entries(r: &mut &[u8]) -> Option<Vec<Entry>> {
    let count = take_len(r)?;
    let mut entries = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        let path = take_bytes(r)?;
        let kind = Kind::from_tag(take(r, 1)?[0])?;
        let digest = take(r, 32)?.try_into().ok()?;
        entries.push(Entry { path, state: State { kind, digest } });
    }
    Some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<Entry> {
        vec![
            Entry { path: b"lib/a.rb".to_vec(), state: State { kind: Kind::File, digest: [7; 32] } },
            Entry { path: b"lib/missing.rb".to_vec(), state: State { kind: Kind::Absent, digest: [0; 32] } },
            Entry { path: b"spec".to_vec(), state: State { kind: Kind::DirListing, digest: [9; 32] } },
        ]
    }

    #[test]
    fn sets_round_trip() {
        assert_eq!(decode_set(&encode_set(&entries())), Some(entries()));
        assert_eq!(decode_set(&encode_set(&[])), Some(vec![]));
    }

    #[test]
    fn traces_round_trip_and_reject_damage() {
        let record = TraceRecord {
            prelude: [3; 32],
            label: b"spec/a_spec.rb".to_vec(),
            created: 1_800_000_000,
            entries: entries(),
            result: vec![0, 1, 2, 255],
        };
        let bytes = record.encode();
        assert_eq!(TraceRecord::decode(&bytes), Some(record));
        assert_eq!(TraceRecord::decode(&bytes[..bytes.len() - 2]), None);
        assert_eq!(TraceRecord::decode(b"garbage"), None);
        assert_eq!(decode_set(&bytes), None, "a trace is not a set");
    }
}
