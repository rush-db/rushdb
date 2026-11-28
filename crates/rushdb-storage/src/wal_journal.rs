//! The command journal a WAL record carries beside its op-set (W4).
//!
//! Up to WAL v2 the journal was the encoded `CommitBatch` as it came in, so
//! a vector load logged each vector twice: once in the batch's
//! `UpsertEmbeddingBinding` and once as the op-set's vector row. From v3 the
//! journal leaves out each vector the op-set stores byte for byte, and
//! decoding puts it back from that row, so every reader of the journal
//! (replay, crash export, replication, PITR) still gets the batch as it was
//! committed.
//!
//! v3 layout: `[elided: u32 LE][mutation index: u32 LE; elided][batch]`,
//! where `batch` is the encoded `CommitBatch` with `vector: None` at each
//! listed index.

use std::collections::{HashMap, HashSet};

use rushdb_types::command::{CommitBatch, Mutation};
use rushdb_types::keys::emb_vector_key;

use crate::Op;

/// The vector-row keys of `batch`'s bindings: only those that carry a
/// vector when `with_vector`, else all of them (a decoded journal's elided
/// bindings carry none).
fn binding_keys(batch: &CommitBatch, with_vector: bool) -> HashSet<Vec<u8>> {
    batch
        .mutations
        .iter()
        .filter_map(|mutation| match mutation {
            Mutation::UpsertEmbeddingBinding {
                binding, vector, ..
            } if vector.is_some() || !with_vector => Some(emb_vector_key(
                batch.tenant,
                binding.space_id,
                binding.vector_slot,
            )),
            _ => None,
        })
        .collect()
}

/// The value `ops` puts at each of `keys`: `None` for a key that any other
/// op, or a second put, also writes. Encoding and decoding read the same
/// rows, so a vector is only elided where decoding finds it again.
fn single_puts<'a>(keys: &HashSet<Vec<u8>>, ops: &'a [Op]) -> HashMap<Vec<u8>, Option<&'a [u8]>> {
    let mut rows: HashMap<Vec<u8>, Option<&'a [u8]>> = HashMap::new();
    for op in ops {
        if !keys.contains(op.key()) {
            continue;
        }
        let value = match op {
            Op::Put(_, value) => Some(value.as_slice()),
            _ => None,
        };
        rows.entry(op.key().to_vec())
            .and_modify(|row| *row = None)
            .or_insert(value);
    }
    rows
}

fn vector_bytes(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// The v3 journal of `batch`, whose expansion is `ops`.
#[must_use]
pub(crate) fn encode(batch: &CommitBatch, ops: &[Op]) -> Vec<u8> {
    let has_vectors = batch.mutations.iter().any(|mutation| {
        matches!(
            mutation,
            Mutation::UpsertEmbeddingBinding {
                vector: Some(_),
                ..
            }
        )
    });
    let mut elided = Vec::new();
    if has_vectors {
        let rows = single_puts(&binding_keys(batch, true), ops);
        for (index, mutation) in batch.mutations.iter().enumerate() {
            let Mutation::UpsertEmbeddingBinding {
                binding,
                vector: Some(vector),
                ..
            } = mutation
            else {
                continue;
            };
            let key = emb_vector_key(batch.tenant, binding.space_id, binding.vector_slot);
            // Only a vector the op-set writes once, with exactly these bytes,
            // can be read back from it.
            if let Some(Some(row)) = rows.get(&key) {
                if *row == vector_bytes(vector).as_slice() {
                    elided.push(u32::try_from(index).expect("mutation index fits u32"));
                }
            }
        }
    }
    let body = if elided.is_empty() {
        rushdb_types::command_codec::encode(batch)
    } else {
        let mut slim = batch.clone();
        for &index in &elided {
            if let Mutation::UpsertEmbeddingBinding { vector, .. } =
                &mut slim.mutations[index as usize]
            {
                *vector = None;
            }
        }
        rushdb_types::command_codec::encode(&slim)
    };
    let mut out = Vec::with_capacity(4 + 4 * elided.len() + body.len());
    out.extend_from_slice(
        &u32::try_from(elided.len())
            .expect("mutation count fits u32")
            .to_le_bytes(),
    );
    for index in &elided {
        out.extend_from_slice(&index.to_le_bytes());
    }
    out.extend_from_slice(&body);
    out
}

/// The `CommitBatch` of a journal written with WAL framing `version`,
/// whose record's op-set is `ops`.
///
/// # Errors
/// Returns a description when the journal is truncated, does not decode,
/// or names a vector its op-set does not store.
pub(crate) fn decode(version: u32, bytes: &[u8], ops: &[Op]) -> Result<CommitBatch, String> {
    let plain = |bytes: &[u8]| {
        rushdb_types::command_codec::decode(bytes).map_err(|e| format!("invalid commit batch: {e}"))
    };
    if version < 3 {
        return plain(bytes);
    }
    let count = bytes
        .get(..4)
        .ok_or("truncated WAL command journal")?
        .try_into()
        .map(u32::from_le_bytes)
        .map_err(|_| "truncated WAL command journal")? as usize;
    let indexes_end = count
        .checked_mul(4)
        .and_then(|len| len.checked_add(4))
        .filter(|&end| end <= bytes.len())
        .ok_or("truncated WAL command journal")?;
    let mut batch = plain(&bytes[indexes_end..])?;
    if count == 0 {
        return Ok(batch);
    }
    let rows = single_puts(&binding_keys(&batch, false), ops);
    for chunk in bytes[4..indexes_end].as_chunks::<4>().0 {
        let index = u32::from_le_bytes(*chunk) as usize;
        let tenant = batch.tenant;
        let Some(Mutation::UpsertEmbeddingBinding {
            binding, vector, ..
        }) = batch.mutations.get_mut(index)
        else {
            return Err(format!(
                "WAL command journal elides mutation {index}, which is not a binding"
            ));
        };
        if vector.is_some() {
            return Err(format!(
                "WAL command journal elides mutation {index}, which kept its vector"
            ));
        }
        let key = emb_vector_key(tenant, binding.space_id, binding.vector_slot);
        let row = rows
            .get(&key)
            .copied()
            .flatten()
            .filter(|row| row.len() % 4 == 0)
            .ok_or_else(|| {
                format!("WAL command journal elides mutation {index}, whose vector row is missing")
            })?;
        *vector = Some(
            row.as_chunks::<4>()
                .0
                .iter()
                .map(|f| f32::from_le_bytes(*f))
                .collect(),
        );
    }
    Ok(batch)
}

#[cfg(test)]
#[path = "wal_journal_tests.rs"]
mod tests;
