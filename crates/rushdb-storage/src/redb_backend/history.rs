//! Current-value rows and the history chain: their encoding, and appending, writing, dropping and pruning versions.

use super::{history_v2, Bound, ReadableTable, StorageError, VersionEntry, VERSION_HEADER};

pub(super) fn encode_current(commit_index: u64, value: &[u8]) -> Vec<u8> {
    let mut row = Vec::with_capacity(VERSION_HEADER + value.len());
    row.extend_from_slice(&commit_index.to_be_bytes());
    row.extend_from_slice(value);
    row
}

/// Split a data row into `(commit index that wrote it, value)`.
pub(super) fn decode_current(row: &[u8]) -> Result<(u64, &[u8]), StorageError> {
    let header = row
        .get(..VERSION_HEADER)
        .and_then(|bytes| <[u8; VERSION_HEADER]>::try_from(bytes).ok())
        .ok_or(StorageError::CorruptLog)?;
    Ok((u64::from_be_bytes(header), &row[VERSION_HEADER..]))
}

/// The value part of a data row.
pub(super) fn current_value(row: &[u8]) -> Result<&[u8], StorageError> {
    decode_current(row).map(|(_, value)| value)
}

/// All sealed-block keys for `data_key`, ascending.
pub(super) fn block_keys(
    blocks: &redb::Table<'_, &[u8], &[u8]>,
    data_key: &[u8],
) -> Result<Vec<Vec<u8>>, String> {
    let prefix = history_v2::block_prefix(data_key);
    let (start, end) = crate::prefix_range(&prefix);
    let mut out = Vec::new();
    for row in blocks
        .range::<&[u8]>((
            Bound::Included(start.as_slice()),
            Bound::Excluded(end.as_slice()),
        ))
        .map_err(|e| e.to_string())?
    {
        out.push(row.map_err(|e| e.to_string())?.0.value().to_vec());
    }
    Ok(out)
}

/// Append one version to a key's history. The newest `<= BLOCK_SIZE` versions
/// live in the `HISTORY` head; when it overflows, the oldest are sealed into an
/// immutable `HISTORY_BLOCK` and linked by `prev`. A hot-key append therefore
/// rewrites only the bounded head, not the whole version list.
pub(super) fn append_history(
    history: &mut redb::Table<'_, &[u8], &[u8]>,
    blocks: &mut redb::Table<'_, &[u8], &[u8]>,
    data_key: &[u8],
    version: VersionEntry,
) -> Result<(), String> {
    let existing = history
        .get(data_key)
        .map_err(|e| e.to_string())?
        .map(|value| value.value().to_vec());
    let (mut prev, mut versions) = match existing {
        Some(raw) => {
            history_v2::decode_block(&raw).map_err(|e| format!("{e}: corrupt history head"))?
        }
        None => (0u64, Vec::new()),
    };
    versions.insert(0, version); // newest first
    if versions.len() > history_v2::BLOCK_SIZE
        || history_v2::encode_block(prev, &versions).len() > history_v2::BLOCK_MAX_BYTES
    {
        // Seal a full BLOCK_SIZE of the oldest versions, leaving the newest in
        // the head. This happens once per BLOCK_SIZE appends, so a hot-key
        // append is amortized O(1) rather than rewriting the whole list.
        let mut take = versions.len().min(history_v2::BLOCK_SIZE);
        while take > 1
            && history_v2::encode_block(prev, &versions[versions.len() - take..]).len()
                > history_v2::BLOCK_MAX_BYTES
        {
            take -= 1;
        }
        let sealed = versions.split_off(versions.len() - take);
        let seq = sealed[0].to_ci;
        blocks
            .insert(
                history_v2::block_key(data_key, seq).as_slice(),
                history_v2::encode_block(prev, &sealed).as_slice(),
            )
            .map_err(|e| e.to_string())?;
        prev = seq;
    }
    history
        .insert(
            data_key,
            history_v2::encode_block(prev, &versions).as_slice(),
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Replace a key's history with `kept` (newest first), deleting every sealed
/// block and rewriting the head/chain.
pub(super) fn write_chain(
    history: &mut redb::Table<'_, &[u8], &[u8]>,
    blocks: &mut redb::Table<'_, &[u8], &[u8]>,
    data_key: &[u8],
    kept: Vec<VersionEntry>,
) -> Result<(), String> {
    for block in block_keys(blocks, data_key)? {
        blocks.remove(block.as_slice()).map_err(|e| e.to_string())?;
    }
    if kept.is_empty() {
        history.remove(data_key).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut remaining = kept;
    let mut chunks: Vec<Vec<VersionEntry>> = Vec::new();
    while !remaining.is_empty() {
        let mut take = remaining.len().min(history_v2::BLOCK_SIZE);
        while take > 1
            && history_v2::encode_block(0, &remaining[..take]).len() > history_v2::BLOCK_MAX_BYTES
        {
            take -= 1;
        }
        chunks.push(remaining.drain(..take).collect());
    }
    let head = chunks.remove(0);
    let mut prev = 0u64;
    for chunk in chunks.into_iter().rev() {
        let seq = chunk[0].to_ci;
        blocks
            .insert(
                history_v2::block_key(data_key, seq).as_slice(),
                history_v2::encode_block(prev, &chunk).as_slice(),
            )
            .map_err(|e| e.to_string())?;
        prev = seq;
    }
    history
        .insert(data_key, history_v2::encode_block(prev, &head).as_slice())
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Drop a key's retained history (head + sealed blocks) and every expiry-index
/// row that points at it. Used by `Set`/`Purge`, which overwrite or erase
/// without retaining a version.
pub(super) fn drop_history_indexed(
    history: &mut redb::Table<'_, &[u8], &[u8]>,
    blocks: &mut redb::Table<'_, &[u8], &[u8]>,
    expiry: &mut redb::Table<'_, &[u8], &[u8]>,
    key: &[u8],
) -> Result<(), String> {
    let mut drop_expiry = |versions: &[VersionEntry]| -> Result<(), String> {
        for version in versions {
            if version.to_ci != 0 {
                expiry
                    .remove(history_v2::expiry_key(version.to_ci, key).as_slice())
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    };
    if let Some(raw) = history.get(key).map_err(|e| e.to_string())? {
        let (_prev, versions) =
            history_v2::decode_block(raw.value()).map_err(|e| format!("{e}: corrupt history"))?;
        drop_expiry(&versions)?;
    }
    history.remove(key).map_err(|e| e.to_string())?;
    for block in block_keys(blocks, key)? {
        if let Some(raw) = blocks.get(block.as_slice()).map_err(|e| e.to_string())? {
            let (_prev, versions) = history_v2::decode_block(raw.value())
                .map_err(|e| format!("{e}: corrupt history block"))?;
            drop_expiry(&versions)?;
        }
        blocks.remove(block.as_slice()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Reclaim versions with `to_ci <= watermark` for one key, removing their
/// expiry rows and rebuilding the chain from the survivors.
pub(super) fn prune_history(
    history: &mut redb::Table<'_, &[u8], &[u8]>,
    blocks: &mut redb::Table<'_, &[u8], &[u8]>,
    expiry: &mut redb::Table<'_, &[u8], &[u8]>,
    data_key: &[u8],
    watermark: u64,
) -> Result<(), String> {
    let mut kept: Vec<VersionEntry> = Vec::new();
    let mut next: Option<u64> = None;
    loop {
        let raw = match next {
            None => history
                .get(data_key)
                .map_err(|e| e.to_string())?
                .map(|value| value.value().to_vec()),
            Some(seq) => blocks
                .get(history_v2::block_key(data_key, seq).as_slice())
                .map_err(|e| e.to_string())?
                .map(|value| value.value().to_vec()),
        };
        let Some(raw) = raw else {
            break;
        };
        let (prev, versions) =
            history_v2::decode_block(&raw).map_err(|e| format!("{e}: corrupt history block"))?;
        for version in versions {
            if version.to_ci == 0 || version.to_ci > watermark {
                kept.push(version);
            } else {
                expiry
                    .remove(history_v2::expiry_key(version.to_ci, data_key).as_slice())
                    .map_err(|e| e.to_string())?;
            }
        }
        if prev == 0 {
            break;
        }
        next = Some(prev);
    }
    write_chain(history, blocks, data_key, kept)
}
