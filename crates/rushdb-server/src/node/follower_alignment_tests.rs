//! A follower runs the same background jobs as its leader (the text index
//! applier, the index builder, history GC with its embedding-slot reclaim,
//! receipt sweep and retention bookkeeping). None of them may commit on the
//! follower: its commit index is the leader's LSN, so a local commit makes
//! it skip one of the leader's records.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::{http, Node, ServerConfig};

const TOKEN: &str = "follower-alignment-token";

fn config(dir: &std::path::Path) -> ServerConfig {
    let mut cfg = ServerConfig {
        port: 0,
        pgwire_port: 0,
        grpc_port: 0,
        bolt_port: 0,
        token: TOKEN.to_string(),
        data_dir: Some(dir.to_path_buf()),
        ..Default::default()
    };
    cfg.resources.tx_log_keep_commits = 100_000;
    // History GC (and so slot reclaim and retention bookkeeping) every second.
    cfg.resources.checkpoint_interval_seconds = 1;
    cfg
}

fn execute(node: &Node, operation: &serde_json::Value) -> serde_json::Value {
    let request: rushdb_protocol::RequestEnvelope =
        serde_json::from_value(json!({ "protocolVersion": 1, "operation": operation })).unwrap();
    let response = crate::protocol::ProtocolExecutor::new(node, None)
        .execute(request)
        .unwrap();
    serde_json::to_value(response).unwrap()["response"].clone()
}

/// The first LSN at which the follower's log is not the leader's, if any.
fn first_divergence(leader: &Node, follower: &Node) -> Option<u64> {
    let theirs = leader.store().try_log_commands_from(1).unwrap();
    let ours = follower.store().try_log_commands_from(1).unwrap();
    ours.iter()
        .zip(&theirs)
        .find(|(ours, theirs)| ours != theirs)
        .map(|(ours, _)| ours.0)
        .or_else(|| (ours.len() > theirs.len()).then(|| ours[theirs.len()].0))
}

fn serve(node: &Arc<Node>, cfg: ServerConfig) -> u16 {
    let (mut router, port) = http::bind_router(cfg, Arc::clone(node)).unwrap();
    std::thread::spawn(move || {
        let _ = router.serve_forever();
    });
    port
}

#[test]
fn a_follower_running_its_background_jobs_keeps_the_leaders_log() {
    use rushdb_protocol::{VectorIndexDefinition, VectorItem};
    let root = rushdb_storage::TempPath::dir("follower-jobs");
    let (leader_dir, follower_dir) = (root.join("leader"), root.join("follower"));
    std::fs::create_dir_all(&leader_dir).unwrap();
    std::fs::create_dir_all(&follower_dir).unwrap();

    let leader = Arc::new(Node::bootstrap(&mut config(&leader_dir)).unwrap());
    execute(
        &leader,
        &json!({"kind": "index", "index": {"kind": "create", "definition":
            {"name": "docs", "label": "Doc", "property": "*", "kind": "text",
             "consistency": "eventual"}}}),
    );
    leader
        .scope()
        .create_vector_index(&VectorIndexDefinition {
            name: Some("emb".into()),
            label: "Doc".into(),
            property: "embedding".into(),
            dimensions: 4,
            similarity: "cosine".into(),
            model: None,
            owner: None,
        })
        .unwrap();
    let leader_port = serve(&leader, config(&leader_dir));
    let mut follower_cfg = config(&follower_dir);
    follower_cfg.resources.replica_of = Some(format!("http://127.0.0.1:{leader_port}"));
    follower_cfg.resources.replica_id = "f-jobs".into();
    let follower = Arc::new(Node::bootstrap(&mut follower_cfg).unwrap());
    serve(&follower, follower_cfg);

    for round in 0..3u8 {
        let ids: Vec<String> = (0..20)
            .map(|n| {
                leader
                    .scope()
                    .create_record(
                        "Doc",
                        &json!({ "body": format!("quick note {round} {n}") }),
                        &[],
                        &json!({}),
                    )
                    .unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        // Bound twice: the first slots become reclaimable.
        for scale in [1.0f32, 2.0] {
            let items: Vec<VectorItem> = ids
                .iter()
                .map(|id| VectorItem {
                    record_id: id.clone(),
                    vector: vec![scale, 1.0, 0.5, f32::from(round)],
                    source_hash: None,
                    index_generation: None,
                })
                .collect();
            leader.scope().upsert_vector_index("emb", &items).unwrap();
        }
        // Several GC ticks and applier passes on both nodes.
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(
            first_divergence(&leader, &follower),
            None,
            "round {round}: the follower's log left the leader's (follower {}, leader {})",
            follower.committed_version(),
            leader.committed_version()
        );
    }
    let search = json!({"kind": "query", "query":
        {"kind": "text", "index": "docs", "query": "quick", "limit": 100}});
    // The index is eventual on both nodes: a write is searchable once the
    // applier has run, so each node gets time to apply the last round.
    for (name, node) in [("leader", &leader), ("follower", &follower)] {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while execute(node, &search)["total"] != json!(60) {
            assert!(
                std::time::Instant::now() < deadline,
                "the {name}'s text index is complete: {}",
                execute(node, &search)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // Idle, with the follower polling: the leader commits (next to)
    // nothing, and the follower holds exactly the leader's log.
    std::thread::sleep(Duration::from_secs(2));
    let before = leader.committed_version();
    std::thread::sleep(Duration::from_secs(10));
    let idle = leader.committed_version() - before;
    assert!(idle <= 2, "an idle leader committed {idle} times in 10 s");
    assert_eq!(follower.committed_version(), leader.committed_version());
    assert_eq!(first_divergence(&leader, &follower), None);
    std::fs::remove_dir_all(&root).ok();
}

/// The leader reclaims a deleted record's vector by its own history floor,
/// which does not see a follower's pinned reads. The reclamation keeps
/// history, so a view the follower pinned before the delete still reads the
/// vector after the reclamation reaches it.
#[test]
fn a_follower_view_pinned_before_a_delete_reads_the_vector_after_reclaim() {
    use rushdb_protocol::{VectorIndexDefinition, VectorItem};
    let root = rushdb_storage::TempPath::dir("follower-reclaim");
    let (leader_dir, follower_dir) = (root.join("leader"), root.join("follower"));
    std::fs::create_dir_all(&leader_dir).unwrap();
    std::fs::create_dir_all(&follower_dir).unwrap();

    let leader = Arc::new(Node::bootstrap(&mut config(&leader_dir)).unwrap());
    leader
        .scope()
        .create_vector_index(&VectorIndexDefinition {
            name: Some("emb".into()),
            label: "Doc".into(),
            property: "embedding".into(),
            dimensions: 2,
            similarity: "cosine".into(),
            model: None,
            owner: None,
        })
        .unwrap();
    let id = leader
        .scope()
        .create_record("Doc", &json!({ "body": "gone soon" }), &[], &json!({}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    leader
        .scope()
        .upsert_vector_index(
            "emb",
            &[VectorItem {
                record_id: id.clone(),
                vector: vec![1.0, 0.0],
                source_hash: None,
                index_generation: None,
            }],
        )
        .unwrap();
    let leader_port = serve(&leader, config(&leader_dir));
    let mut follower_cfg = config(&follower_dir);
    follower_cfg.resources.replica_of = Some(format!("http://127.0.0.1:{leader_port}"));
    follower_cfg.resources.replica_id = "f-reclaim".into();
    let follower = Arc::new(Node::bootstrap(&mut follower_cfg).unwrap());
    serve(&follower, follower_cfg);
    let caught_up = |target: u64| {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while follower.committed_version() < target {
            assert!(std::time::Instant::now() < deadline, "follower caught up");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    caught_up(leader.committed_version());

    let engine = rushdb_vector::VectorEngine::new(Arc::new(rushdb_lmpg::Lmpg::new(
        follower.store(),
        rushdb_types::ids::TenantId::SINGLE,
    )));
    let space = engine.lookup_space_by_alias("emb").unwrap().unwrap();
    let slot = engine.bindings_of(space.space_id).unwrap()[0].vector_slot;
    let key = rushdb_types::keys::emb_vector_key(
        rushdb_types::ids::TenantId::SINGLE,
        space.space_id,
        slot,
    );
    let pinned = follower
        .store()
        .read_at(follower.committed_version())
        .unwrap();
    let bytes = pinned
        .get(&key)
        .unwrap()
        .expect("the follower holds the vector");

    leader.scope().delete_record(&id).unwrap();
    leader.scope().revalidate_vector_index("emb").unwrap();
    leader.store().gc(u64::MAX).unwrap();
    assert!(leader.reclaim_vector_slots(u64::MAX).unwrap() >= 1);
    assert!(leader.store().try_get(&key).unwrap().is_none());
    caught_up(leader.committed_version());

    assert!(
        follower.store().try_get(&key).unwrap().is_none(),
        "reclaimed on the follower"
    );
    assert_eq!(pinned.get(&key).unwrap(), Some(bytes));
    assert_eq!(first_divergence(&leader, &follower), None);
    drop(pinned);
    std::fs::remove_dir_all(&root).ok();
}
