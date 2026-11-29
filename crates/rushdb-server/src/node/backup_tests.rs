//! An offline base holds every commit the store has, even one only the WAL
//! holds (the materializer had not written it into the store file).

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::{Node, ServerConfig};

fn config(dir: &std::path::Path) -> ServerConfig {
    ServerConfig {
        data_dir: Some(dir.to_path_buf()),
        ..Default::default()
    }
}

fn snapshot(node: &Node) -> Vec<u8> {
    let mut out = Vec::new();
    node.export_snapshot(&mut out, &[]).unwrap();
    out
}

#[test]
fn an_offline_base_holds_commits_not_yet_in_the_store_file() {
    let root = rushdb_storage::TempPath::dir("offline-base-gap");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let node = Arc::new(Node::bootstrap(&mut config(&data)).unwrap());
    let write = |node: &Node, from: u64, to: u64| {
        for i in from..to {
            node.scope()
                .create_record("S", &json!({ "u": i }), &[], &json!({}))
                .unwrap();
        }
    };
    write(&node, 0, 5);
    // These five are published (in the WAL) but not in the store file, as
    // after an unclean stop once the WAL has been replayed at open.
    node.store().pause_materialization(true);
    write(&node, 5, 10);
    let resume = {
        let node = Arc::clone(&node);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            node.store().pause_materialization(false);
        })
    };
    // What the base must hold; taking it then commits its retention
    // acknowledgement.
    let (committed, expected) = (node.committed_version(), snapshot(&node));
    let manifest = node.backup_base_offline(&root.join("base")).unwrap();
    resume.join().unwrap();
    assert_eq!(manifest.commit_index, committed);
    drop(node);
    let restored = root.join("restored");
    crate::archive::restore_base_into(&root.join("base"), &restored).unwrap();
    let restored_node = Node::bootstrap(&mut config(&restored)).unwrap();
    assert_eq!(
        snapshot(&restored_node),
        expected,
        "the base holds every commit"
    );
    drop(restored_node);
    std::fs::remove_dir_all(root).ok();
}
