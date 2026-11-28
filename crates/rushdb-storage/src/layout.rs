//! Durable storage-layout identity and shard-set validation.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAGIC: &str = "RUSHDB_LAYOUT";
/// v2 (2026-10-07): data rows carry the commit index that wrote them as an
/// 8-byte header and the separate `created` table is gone; conflict
/// summaries are no longer stored.
/// v3: tenant keys start with `[TENANT_NS][tenant u32]` from the
/// tenant directory instead of `T/<32-byte digest>`.
/// v4: layout v3 — slim occurrence rows, label-scoped presence,
/// value dictionary and counters derived at apply time (DC10–DC12); no
/// posting rows.
/// v5 (lever C, 2026-10-10): record-header, label-member, occurrence,
/// presence and value-dictionary keys encode ordinals and property ids as
/// order-preserving variable-length integers (`keys::push_ord`).
/// v6 (2026-10-27): values too long for the value dictionary are refcounted
/// by digest at apply time (`C_LONG_VALUE`, `C_LONG_DISTINCT`), so their
/// distinct counts are exact without a scan; a v5 store lacks those rows.
/// v7 (3.0.14): a datetime is stored as microseconds and its UTC offset,
/// no longer as epoch milliseconds. A v6 store opens (its datetimes still
/// decode) and the server's data migration rewrites them, then records the current version
/// ([`complete_format_upgrade`]); a release before 3.0.14 refuses a v7
/// store rather than misread its datetimes.
/// v8 (3.0.16): the WAL's command journal leaves out vectors its op-set
/// stores (WAL framing v3, [`crate::wal_journal`]). Nothing in the files is
/// rewritten: a v7 store is recorded as v8 when it opens, before it writes
/// a v3 record, so a release before 3.0.16 refuses it rather than read
/// records it cannot decode.
const FORMAT_VERSION: u32 = 8;
/// The format before the WAL journal change, upgraded in place on open.
const PRE_JOURNAL_FORMAT_VERSION: u32 = 7;
/// The format version a store may still be in, waiting for its data
/// migration to the current one.
const MIGRATING_FORMAT_VERSION: u32 = 6;
/// v2: 4-byte directory ordinals replace 32-byte scope digests.
const TENANT_ENCODING_VERSION: u32 = 2;
const HISTORY_VERSION: u32 = 2;

/// Validated persisted layout identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayoutInfo {
    /// Stable database identity from the manifest.
    pub database_id: String,
    /// Whether the store is still in the previous format, waiting for its
    /// data migration.
    pub migrating: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LayoutManifest {
    magic: String,
    format_version: u32,
    database_id: String,
    tenant_encoding_version: u32,
    history_version: u32,
    shard_count: usize,
    shard_files: Vec<String>,
}

fn manifest_path(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".layout.json");
    PathBuf::from(value)
}

fn shard_name(path: &Path, shard: usize) -> String {
    if shard == 0 {
        path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    } else {
        format!(
            "{}-{shard}",
            path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned()
            )
        )
    }
}

fn shard_path(path: &Path, shard: usize) -> PathBuf {
    if shard == 0 {
        path.to_path_buf()
    } else {
        let mut value = path.as_os_str().to_os_string();
        value.push(format!("-{shard}"));
        PathBuf::from(value)
    }
}

/// Validate an existing layout before opening any writable shard.
pub(crate) fn validate_layout(
    path: &Path,
    shard_count: usize,
) -> Result<Option<LayoutInfo>, String> {
    let manifest = manifest_path(path);
    let raw = match std::fs::read(&manifest) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if path.exists() {
                return Err(format!(
                    "storage at {} has no layout manifest; existing stores must use the current format",
                    path.display()
                ));
            }
            return Ok(None);
        }
        Err(error) => {
            return Err(format!(
                "read storage layout manifest {}: {error}",
                manifest.display()
            ));
        }
    };
    let value: LayoutManifest = serde_json::from_slice(&raw)
        .map_err(|error| format!("corrupt storage layout manifest: {error}"))?;
    if value.magic != MAGIC {
        return Err("unsupported storage layout manifest".into());
    }
    if ![
        FORMAT_VERSION,
        PRE_JOURNAL_FORMAT_VERSION,
        MIGRATING_FORMAT_VERSION,
    ]
    .contains(&value.format_version)
    {
        return Err(format!(
            "unsupported storage format version {}; this build uses version {FORMAT_VERSION} \
             (stores written by older builds must be recreated or restored from a logical export)",
            value.format_version
        ));
    }
    if value.tenant_encoding_version != TENANT_ENCODING_VERSION
        || value.history_version != HISTORY_VERSION
    {
        return Err("incompatible storage encoding/history version".into());
    }
    if value.shard_count != shard_count {
        return Err(format!(
            "storage shard count {} does not match configured {shard_count}",
            value.shard_count
        ));
    }
    let expected: Vec<String> = (0..shard_count)
        .map(|shard| shard_name(path, shard))
        .collect();
    if value.shard_files != expected {
        return Err("storage layout shard file set does not match the manifest".into());
    }
    for shard in 0..shard_count {
        if !shard_path(path, shard).is_file() {
            return Err(format!("storage layout is missing shard {shard}"));
        }
    }
    if value.format_version == PRE_JOURNAL_FORMAT_VERSION {
        complete_format_upgrade(path)?;
    }
    Ok(Some(LayoutInfo {
        database_id: value.database_id,
        migrating: value.format_version == MIGRATING_FORMAT_VERSION,
    }))
}

/// Persist a new layout manifest after all shard backends have opened.
pub fn create_manifest(path: &Path, shard_count: usize) -> Result<String, String> {
    let database_id = uuid::Uuid::now_v7().to_string();
    let value = LayoutManifest {
        magic: MAGIC.into(),
        format_version: FORMAT_VERSION,
        database_id: database_id.clone(),
        tenant_encoding_version: TENANT_ENCODING_VERSION,
        history_version: HISTORY_VERSION,
        shard_count,
        shard_files: (0..shard_count)
            .map(|shard| shard_name(path, shard))
            .collect(),
    };
    write_manifest(path, &value)?;
    Ok(database_id)
}

/// Record that a store's data migration to the current format finished:
/// its manifest names the current format version, everything else kept.
/// Atomic (a temporary file renamed over the manifest): a crash leaves the
/// previous version, and the migration runs again.
pub(crate) fn complete_format_upgrade(path: &Path) -> Result<(), String> {
    let manifest = manifest_path(path);
    let raw = std::fs::read(&manifest).map_err(|error| {
        format!(
            "read storage layout manifest {}: {error}",
            manifest.display()
        )
    })?;
    let mut value: LayoutManifest = serde_json::from_slice(&raw)
        .map_err(|error| format!("corrupt storage layout manifest: {error}"))?;
    if value.format_version == FORMAT_VERSION {
        return Ok(());
    }
    value.format_version = FORMAT_VERSION;
    write_manifest(path, &value)
}

fn write_manifest(path: &Path, value: &LayoutManifest) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let manifest = manifest_path(path);
    let temporary = manifest.with_extension("json.tmp");
    if let Some(parent) = manifest.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary).map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
    }
    std::fs::rename(&temporary, &manifest).map_err(|error| error.to_string())?;
    sync_parent_directory(&manifest)
}

fn sync_parent_directory(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "layout manifest has no parent directory".to_string())?;
    let file = std::fs::File::open(parent)
        .map_err(|error| format!("open layout parent for fsync: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("fsync layout parent directory: {error}"))
}

impl crate::Store {
    /// Whether the store opened in the previous layout format (written by
    /// 3.0.13 or before): its data migration must run before it serves, then
    /// [`Self::complete_format_upgrade`] records the current format.
    #[must_use]
    pub fn format_migrating(&self) -> bool {
        self.format_migrating
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Record that the data migration to the current layout format
    /// finished: the manifest names the current format, so the next start
    /// neither migrates nor checks. A no-op for a store without a file or
    /// already current.
    ///
    /// # Errors
    /// Returns [`crate::StorageError::Durability`] when the manifest cannot be
    /// rewritten; the store stays migrating and the next start migrates again.
    pub fn complete_format_upgrade(&self) -> Result<(), crate::StorageError> {
        if !self.format_migrating() {
            return Ok(());
        }
        let path = self.health.cleanup(self.data_path.lock()).clone();
        if let Some(path) = path {
            complete_format_upgrade(&path).map_err(crate::StorageError::Durability)?;
        }
        self.format_migrating
            .store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_manifest_rejects_shard_mismatch_and_missing_files() {
        let root = crate::TempPath::dir("layout");
        let path = root.join("rushdb.redb");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, []).unwrap();
        std::fs::write(root.join("rushdb.redb-1"), []).unwrap();
        create_manifest(&path, 2).unwrap();
        assert!(validate_layout(&path, 1).is_err());
        std::fs::remove_file(root.join("rushdb.redb-1")).unwrap();
        assert!(validate_layout(&path, 2).is_err());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn existing_store_without_manifest_is_rejected() {
        let root = crate::TempPath::dir("layout");
        let path = root.join("legacy.redb");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, []).unwrap();
        let error = validate_layout(&path, 1).unwrap_err();
        assert!(error.contains("no layout manifest"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn layout_manifest_read_errors_do_not_look_like_missing_manifests() {
        let root = crate::TempPath::dir("layout");
        let path = root.join("io-error.redb");
        let manifest = manifest_path(&path);
        std::fs::create_dir_all(&manifest).unwrap();
        std::fs::write(&path, []).unwrap();
        let error = validate_layout(&path, 1).unwrap_err();
        assert!(error.contains("read storage layout manifest"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_v6_store_opens_migrating_and_its_upgrade_records_the_current_format() {
        let root = crate::TempPath::dir("layout");
        let path = root.join("marked.redb");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, []).unwrap();
        let id = create_manifest(&path, 1).unwrap();
        let manifest = manifest_path(&path);
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        value["format_version"] = serde_json::json!(6);
        std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
        let info = validate_layout(&path, 1).unwrap().unwrap();
        assert!(info.migrating);
        complete_format_upgrade(&path).unwrap();
        let info = validate_layout(&path, 1).unwrap().unwrap();
        assert!(!info.migrating);
        assert_eq!(info.database_id, id);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn a_v7_store_is_recorded_as_v8_when_it_opens_and_a_newer_one_is_refused() {
        let root = crate::TempPath::dir("layout");
        let path = root.join("journal.redb");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, []).unwrap();
        let id = create_manifest(&path, 1).unwrap();
        let manifest = manifest_path(&path);
        let set_version = |version: u32| {
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
            value["format_version"] = serde_json::json!(version);
            std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
        };
        let version = || -> u64 {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
            value["format_version"].as_u64().unwrap()
        };
        set_version(7);
        let info = validate_layout(&path, 1).unwrap().unwrap();
        assert!(!info.migrating, "v7 to v8 rewrites no data");
        assert_eq!((info.database_id, version()), (id, 8));
        set_version(9);
        assert!(validate_layout(&path, 1)
            .unwrap_err()
            .contains("unsupported storage format version 9"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn pre_layout_v3_stores_are_rejected() {
        let root = crate::TempPath::dir("layout");
        let path = root.join("marked.redb");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, []).unwrap();
        create_manifest(&path, 1).unwrap();
        let manifest = manifest_path(&path);
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        assert!(validate_layout(&path, 1).unwrap().is_some());
        // A format-3 store has posting rows and no derived rows.
        value["format_version"] = serde_json::json!(3);
        std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(validate_layout(&path, 1)
            .unwrap_err()
            .contains("unsupported storage format version 3"));
        std::fs::remove_dir_all(root).ok();
    }
}
