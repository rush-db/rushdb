//! The v3 command journal round-trips every batch, and leaves out only the
//! vectors its op-set stores byte for byte.

use rushdb_types::command::{CommitBatch, IsolationMode, Mutation, COMMAND_VERSION};
use rushdb_types::ids::{OwnerKind, TenantId};
use rushdb_types::keys::emb_vector_key;
use rushdb_types::occurrence::{BindingStatus, EmbeddingBinding};
use uuid::Uuid;

use super::{decode, encode};
use crate::Op;

fn binding(space_id: u64, vector_slot: u64) -> EmbeddingBinding {
    EmbeddingBinding {
        space_id,
        owner_kind: OwnerKind::Record,
        owner_ord: vector_slot,
        pid: 7,
        elem: 0,
        vector_slot,
        source_hash: 11,
        source_hash_tracked: false,
        status: BindingStatus::Ready,
    }
}

fn upsert(space_id: u64, slot: u64, vector: Option<Vec<f32>>) -> Mutation {
    Mutation::UpsertEmbeddingBinding {
        binding: binding(space_id, slot),
        vector,
        expect_live_hash: false,
    }
}

fn batch(tenant: TenantId, mutations: Vec<Mutation>) -> CommitBatch {
    CommitBatch {
        command_version: COMMAND_VERSION,
        tenant,
        transaction_id: "t".to_owned(),
        commit_key: Uuid::nil(),
        start_index: 0,
        isolation: IsolationMode::ReadCommitted,
        preconditions: vec![],
        mutations,
    }
}

fn row(tenant: TenantId, space: u64, slot: u64, vector: &[f32]) -> Op {
    Op::Put(
        emb_vector_key(tenant, space, slot),
        vector.iter().flat_map(|f| f.to_le_bytes()).collect(),
    )
}

/// Bytes of the plain encoding, compared bit for bit (NaN payloads too).
fn plain(batch: &CommitBatch) -> Vec<u8> {
    rushdb_types::command_codec::encode(batch)
}

#[test]
fn a_vector_the_op_set_stores_is_left_out_and_restored_bit_for_bit() {
    let tenant = TenantId::from_ordinal(3);
    let odd = vec![f32::from_bits(0x7fc0_1234), -0.0, f32::MIN_POSITIVE, 1.5];
    let committed = batch(tenant, vec![upsert(1, 4, Some(odd.clone()))]);
    let ops = vec![Op::Put(b"other".to_vec(), vec![1]), row(tenant, 1, 4, &odd)];
    let journal = encode(&committed, &ops);
    assert!(
        journal.len() + 4 * odd.len() <= plain(&committed).len() + 8,
        "the vector is not in the journal"
    );
    assert_eq!(&journal[..8], &[1, 0, 0, 0, 0, 0, 0, 0]);
    let decoded = decode(3, &journal, &ops).unwrap();
    assert_eq!(plain(&decoded), plain(&committed));
}

#[test]
fn a_vector_the_op_set_does_not_store_exactly_once_stays_in_the_journal() {
    let tenant = TenantId::from_ordinal(1);
    let v = vec![1.0, 2.0];
    let cases: Vec<(&str, Vec<Op>)> = vec![
        ("no row", vec![]),
        ("other bytes", vec![row(tenant, 1, 4, &[1.0, 2.5])]),
        (
            "written twice",
            vec![row(tenant, 1, 4, &v), row(tenant, 1, 4, &v)],
        ),
        (
            "deleted after",
            vec![row(tenant, 1, 4, &v), Op::Del(emb_vector_key(tenant, 1, 4))],
        ),
        (
            "other tenant",
            vec![row(TenantId::from_ordinal(2), 1, 4, &v)],
        ),
        ("other slot", vec![row(tenant, 1, 5, &v)]),
    ];
    for (case, ops) in cases {
        let committed = batch(tenant, vec![upsert(1, 4, Some(v.clone()))]);
        let journal = encode(&committed, &ops);
        assert_eq!(&journal[..4], &[0, 0, 0, 0], "{case}");
        assert_eq!(&journal[4..], plain(&committed).as_slice(), "{case}");
        assert_eq!(
            plain(&decode(3, &journal, &ops).unwrap()),
            plain(&committed),
            "{case}"
        );
    }
}

#[test]
fn a_batch_mixing_kept_left_out_and_vectorless_bindings_round_trips() {
    let tenant = TenantId::single();
    let (a, b, c) = (vec![0.25; 8], vec![-3.0; 8], vec![9.0; 8]);
    let committed = batch(
        tenant,
        vec![
            upsert(1, 0, Some(a.clone())),
            Mutation::CreateRecordHeader {
                record_id: [5; 16],
                ordinal: 9,
                label: "Doc".to_owned(),
            },
            upsert(1, 1, None),
            upsert(2, 0, Some(b.clone())),
            upsert(1, 2, Some(c)),
        ],
    );
    // Slot 2 of space 1 has no row: it stays inline; a and b are left out.
    let ops = vec![row(tenant, 2, 0, &b), row(tenant, 1, 0, &a)];
    let journal = encode(&committed, &ops);
    assert_eq!(&journal[..12], &[2, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]);
    assert_eq!(
        plain(&decode(3, &journal, &ops).unwrap()),
        plain(&committed)
    );
}

#[test]
fn a_v2_journal_is_the_plain_batch() {
    let committed = batch(TenantId::single(), vec![upsert(1, 0, Some(vec![1.0]))]);
    let decoded = decode(2, &plain(&committed), &[]).unwrap();
    assert_eq!(plain(&decoded), plain(&committed));
}

#[test]
fn a_journal_naming_a_missing_row_or_a_wrong_mutation_is_refused() {
    let tenant = TenantId::single();
    let v = vec![1.0, 2.0];
    let committed = batch(tenant, vec![upsert(1, 0, Some(v.clone()))]);
    let ops = vec![row(tenant, 1, 0, &v)];
    let journal = encode(&committed, &ops);
    assert!(decode(3, &journal, &[])
        .unwrap_err()
        .contains("vector row is missing"));
    let mut wrong = journal.clone();
    wrong[4..8].copy_from_slice(&5u32.to_le_bytes());
    assert!(decode(3, &wrong, &ops)
        .unwrap_err()
        .contains("not a binding"));
    assert!(decode(3, &journal[..6], &ops)
        .unwrap_err()
        .contains("truncated"));
}
