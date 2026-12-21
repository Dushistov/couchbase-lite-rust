//! Basic push and pull replication against Sync Gateway

#[allow(dead_code)] // This shared module also contains helpers for other test binaries.
mod support;

use couchbase_lite::{ffi::C4ReplicatorMode, *};
use couchbase_lite_core_sys::c4_getObjectCount;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
use support::{init_test_env, wait_for_litecore_cleanup};
use tokio::runtime;
use uuid::Uuid;

type ValidationEvents = Arc<Mutex<Vec<(CollectionSpec, bool)>>>;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SmokeDocument {
    title: String,
    numbers: Vec<i32>,
}

#[ignore]
#[test]
fn test_replication_round_trip() {
    let Some((url, auth, tmp_dir)) = init_test_env() else {
        println!("SKIPPING test_replication_round_trip, Sync Gateway is not configured");
        return;
    };

    let initial_objects = unsafe { c4_getObjectCount() };
    let runtime = runtime::Runtime::new().unwrap();
    Database::init_socket_impl(runtime.handle().clone());

    let db_path = tmp_dir.path().join("smoke.cblite2");
    let docs = [
        SmokeDocument {
            title: "first".into(),
            numbers: vec![1, 2, 3],
        },
        SmokeDocument {
            title: "second".into(),
            numbers: vec![],
        },
        SmokeDocument {
            title: "third".into(),
            numbers: vec![-1, 0, 42],
        },
    ];
    let prefix = Uuid::new_v4();
    let ids: Vec<_> = (0..docs.len())
        .map(|index| format!("smoke-{prefix}-{index}"))
        .collect();

    let mut db = Database::open_with_flags(&db_path, DatabaseFlags::CREATE).unwrap();
    {
        let mut transaction = db.transaction().unwrap();
        for (id, body) in ids.iter().zip(&docs) {
            let mut doc = Document::new_with_id(id.as_str(), body).unwrap();
            transaction.save(&mut doc).unwrap();
        }
        transaction.commit().unwrap();
    }
    assert_eq!(db.document_count(), docs.len() as u64);
    replicate_once(
        &db,
        &url,
        auth.clone(),
        C4ReplicatorMode::kC4OneShot,
        C4ReplicatorMode::kC4Disabled,
    );
    assert_eq!(
        replicate_explicit_default_without_reset(&db, &url, auth.clone()),
        0
    );
    drop(db);
    wait_for_litecore_cleanup(initial_objects);

    fs::remove_dir_all(&db_path).unwrap();
    let db = Database::open_with_flags(&db_path, DatabaseFlags::CREATE).unwrap();
    assert_eq!(db.document_count(), 0);
    replicate_once(
        &db,
        &url,
        auth,
        C4ReplicatorMode::kC4Disabled,
        C4ReplicatorMode::kC4OneShot,
    );

    for (id, expected) in ids.iter().zip(&docs) {
        let actual: SmokeDocument = db.get_existing(id).unwrap().decode_body().unwrap();
        assert_eq!(&actual, expected, "document {id}");
    }
    drop(db);
    wait_for_litecore_cleanup(initial_objects);
}

fn replicate_once(
    db: &Database,
    url: &str,
    auth: ReplicatorAuthentication,
    push: C4ReplicatorMode,
    pull: C4ReplicatorMode,
) {
    let (state_tx, state_rx) = mpsc::channel();
    let params = ReplicatorParameters::default()
        .with_auth(auth)
        .with_push_mode(push)
        .with_pull_mode(pull)
        .with_validation_func(|_: ffi::C4CollectionSpec, _, _, _, _| true)
        .with_state_changed_callback(move |state| {
            let _ = state_tx.send(state);
        });
    let mut replicator = Replicator::new(db, url, params).unwrap();
    replicator.start(false).unwrap();

    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        match state_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("replication did not stop")
        {
            ReplicatorState::Stopped(Error::C4Error(error)) if error.code == 0 => break,
            ReplicatorState::Stopped(error) => panic!("replication failed: {error:?}"),
            _ => {}
        }
    }
    replicator.stop_and_wait().unwrap();
}

fn replicate_explicit_default_without_reset(
    db: &Database,
    url: &str,
    auth: ReplicatorAuthentication,
) -> usize {
    let (state_tx, state_rx) = mpsc::channel();
    let ended = Arc::new(AtomicUsize::new(0));
    let ended_callback = ended.clone();
    let params = ReplicatorParameters::default()
        .with_auth(auth)
        .with_collections(vec![ReplicationCollection::new(
            CollectionSpec::default(),
            C4ReplicatorMode::kC4OneShot,
            C4ReplicatorMode::kC4Disabled,
        )])
        .with_documents_ended_callback(
            move |_, docs: &mut dyn Iterator<Item = &ffi::C4DocumentEnded>| {
                ended_callback.fetch_add(docs.count(), Ordering::SeqCst);
            },
        )
        .with_state_changed_callback(move |state| {
            let _ = state_tx.send(state);
        });
    let mut repl = Replicator::new(db, url, params).unwrap();
    repl.start(false).unwrap();
    wait_for_collection_replication(&state_rx);
    repl.stop_and_wait().unwrap();
    drop(repl);
    ended.load(Ordering::SeqCst)
}

#[ignore]
#[test]
fn test_replication_collections_mixed_modes() {
    let Ok(url) = env::var("SG_COLLECTIONS_URL") else {
        println!("SKIPPING collection replication: SG_COLLECTIONS_URL is not set");
        return;
    };
    let Some((_, auth, dir)) = init_test_env() else {
        return;
    };
    let initial_objects = unsafe { c4_getObjectCount() };
    let runtime = runtime::Runtime::new().unwrap();
    Database::init_socket_impl(runtime.handle().clone());
    let roses = CollectionSpec::new("flowers", "roses");
    let tulips = CollectionSpec::new("flowers", "tulips");
    let prefix = Uuid::new_v4();
    let rose_id = format!("rose-{prefix}");
    let filtered_rose_id = format!("filtered-rose-{prefix}");
    let tulip_id = format!("tulip-{prefix}");

    println!("Seeding Sync Gateway flowers.tulips with {tulip_id}");
    let mut seed =
        Database::open_with_flags(&dir.path().join("seed.cblite2"), DatabaseFlags::CREATE).unwrap();
    seed.create_collection(&tulips).unwrap();
    let mut tulip = Document::new_with_id(
        tulip_id.as_str(),
        &SmokeDocument {
            title: "tulip".into(),
            numbers: vec![],
        },
    )
    .unwrap();
    {
        let mut tx = seed.transaction().unwrap();
        tx.collection(&tulips).unwrap().save(&mut tulip).unwrap();
        tx.commit().unwrap();
    }
    replicate_collections_once(
        &seed,
        &url,
        auth.clone(),
        vec![ReplicationCollection::new(
            tulips.clone(),
            C4ReplicatorMode::kC4OneShot,
            C4ReplicatorMode::kC4Disabled,
        )],
        None,
        false,
    );

    println!("Preparing local flowers.roses with {rose_id} and {filtered_rose_id}");
    let mut mixed =
        Database::open_with_flags(&dir.path().join("mixed.cblite2"), DatabaseFlags::CREATE)
            .unwrap();
    mixed.create_collection(&roses).unwrap();
    mixed.create_collection(&tulips).unwrap();
    let mut rose = Document::new_with_id(
        rose_id.as_str(),
        &SmokeDocument {
            title: "rose".into(),
            numbers: vec![1],
        },
    )
    .unwrap();
    let mut filtered_rose = Document::new_with_id(
        filtered_rose_id.as_str(),
        &SmokeDocument {
            title: "filtered rose".into(),
            numbers: vec![],
        },
    )
    .unwrap();
    {
        let mut tx = mixed.transaction().unwrap();
        tx.collection(&roses).unwrap().save(&mut rose).unwrap();
        tx.collection(&roses)
            .unwrap()
            .save(&mut filtered_rose)
            .unwrap();
        tx.commit().unwrap();
    }
    let validations = Arc::new(Mutex::new(Vec::new()));
    let config = vec![
        ReplicationCollection::new(
            roses.clone(),
            C4ReplicatorMode::kC4OneShot,
            C4ReplicatorMode::kC4Disabled,
        )
        .with_document_ids(vec![rose_id.clone()]),
        ReplicationCollection::new(
            tulips.clone(),
            C4ReplicatorMode::kC4Disabled,
            C4ReplicatorMode::kC4OneShot,
        ),
    ];
    println!("Pushing only {rose_id} from flowers.roses and pulling flowers.tulips");
    replicate_collections_once(
        &mixed,
        &url,
        auth.clone(),
        config.clone(),
        Some(validations.clone()),
        false,
    );
    println!("Checking that {tulip_id} arrived and passed the pull validation callback");
    let loaded = mixed
        .collection(&tulips)
        .unwrap()
        .unwrap()
        .get_existing(&tulip_id)
        .unwrap();
    assert_eq!(loaded.collection_spec(), Some(&tulips));
    assert_eq!(
        loaded.decode_body::<SmokeDocument>().unwrap().title,
        "tulip"
    );
    assert!(validations
        .lock()
        .unwrap()
        .iter()
        .any(|(spec, deleted)| spec == &tulips && !deleted));

    println!("Pulling flowers.roses into a separate database to check the document ID filter");
    let mut verify =
        Database::open_with_flags(&dir.path().join("verify.cblite2"), DatabaseFlags::CREATE)
            .unwrap();
    verify.create_collection(&roses).unwrap();
    replicate_collections_once(
        &verify,
        &url,
        auth.clone(),
        vec![ReplicationCollection::new(
            roses.clone(),
            C4ReplicatorMode::kC4Disabled,
            C4ReplicatorMode::kC4OneShot,
        )],
        None,
        false,
    );
    println!("Checking that {rose_id} arrived but {filtered_rose_id} did not");
    assert_eq!(
        verify
            .collection(&roses)
            .unwrap()
            .unwrap()
            .get_existing(&rose_id)
            .unwrap()
            .decode_body::<SmokeDocument>()
            .unwrap()
            .title,
        "rose"
    );
    assert!(verify
        .collection(&roses)
        .unwrap()
        .unwrap()
        .get_existing(&filtered_rose_id)
        .is_err());

    println!("Deleting {tulip_id} in the seed database and pushing its tombstone");
    {
        let mut tx = seed.transaction().unwrap();
        tx.collection(&tulips).unwrap().delete(&mut tulip).unwrap();
        tx.commit().unwrap();
    }
    replicate_collections_once(
        &seed,
        &url,
        auth.clone(),
        vec![ReplicationCollection::new(
            tulips.clone(),
            C4ReplicatorMode::kC4OneShot,
            C4ReplicatorMode::kC4Disabled,
        )],
        None,
        false,
    );
    println!("Pulling the tombstone into the mixed database and restarting the replicator");
    replicate_collections_once(&mixed, &url, auth, config, Some(validations.clone()), true);
    println!("Checking the local deletion flag and pull validation after restart");
    assert!(mixed
        .collection(&tulips)
        .unwrap()
        .unwrap()
        .get_existing(&tulip_id)
        .unwrap()
        .flags()
        .unwrap()
        .contains(DocumentFlags::DELETED));
    assert!(validations
        .lock()
        .unwrap()
        .iter()
        .any(|(spec, deleted)| spec == &tulips && *deleted));
    drop((rose, filtered_rose, tulip, seed, mixed, verify));
    wait_for_litecore_cleanup(initial_objects);
}

fn replicate_collections_once(
    db: &Database,
    url: &str,
    auth: ReplicatorAuthentication,
    collections: Vec<ReplicationCollection>,
    validations: Option<ValidationEvents>,
    restart: bool,
) {
    let (state_tx, state_rx) = mpsc::channel();
    let params = ReplicatorParameters::default()
        .with_auth(auth.clone())
        .with_collections(collections)
        .with_validation_func(move |spec, _, _, flags, _| {
            if let Some(events) = &validations {
                // SAFETY: LiteCore keeps the collection strings valid during this callback.
                let spec = unsafe { CollectionSpec::from_native(spec) }.unwrap();
                events.lock().unwrap().push((
                    spec,
                    flags & ffi::C4RevisionFlags::kRevDeleted != ffi::C4RevisionFlags(0),
                ));
            }
            true
        })
        .with_state_changed_callback(move |state| {
            let _ = state_tx.send(state);
        });
    let mut repl = Replicator::new(db, url, params).unwrap();
    repl.start(false).unwrap();
    wait_for_collection_replication(&state_rx);
    if restart {
        repl = repl.restart(db, url, &auth, false).unwrap();
        wait_for_collection_replication(&state_rx);
    }
    repl.stop_and_wait().unwrap();
    drop(repl);
}

fn wait_for_collection_replication(state_rx: &mpsc::Receiver<ReplicatorState>) {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        match state_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("collection replication did not stop")
        {
            ReplicatorState::Stopped(Error::C4Error(error)) if error.code == 0 => break,
            ReplicatorState::Stopped(error) => panic!("collection replication failed: {error:?}"),
            _ => {}
        }
    }
}
