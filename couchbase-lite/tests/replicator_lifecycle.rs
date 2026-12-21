//! Own process: LiteCore's socket factory keeps the first registered runtime
use couchbase_lite::{
    Database, DatabaseFlags, Replicator, ReplicatorAuthentication, ReplicatorParameters,
    ReplicatorState,
};
use std::{
    net::TcpListener,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

struct Released(mpsc::Sender<()>);
impl Drop for Released {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[test]
fn test_reentrant_stop_disposal_and_drop_during_callback() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    Database::init_socket_impl(runtime.handle().clone());
    let initial_objects = unsafe { couchbase_lite::ffi::c4_getObjectCount() };
    let dir = tempfile::tempdir().unwrap();
    let db =
        Database::open_with_flags(&dir.path().join("lifecycle.cblite2"), DatabaseFlags::CREATE)
            .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/db", listener.local_addr().unwrap());
    drop(listener); // Connection refusal drives the continuous replicator Offline.

    for drop_in_callback in [false, true] {
        let owner = Arc::new(Mutex::new(None::<Replicator>));
        let callback_owner = owner.clone();
        let (events_tx, events_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (released_tx, released_rx) = mpsc::channel();
        let capture = Released(released_tx);
        let params = ReplicatorParameters::default().with_state_changed_callback(move |state| {
            let _ = &capture;
            if matches!(state, ReplicatorState::Offline) {
                let mut repl = callback_owner.lock().unwrap().take().unwrap();
                assert!(repl.stop_and_wait().is_err());
                // Offline stop reports Stopped synchronously; status dispatch must queue it.
                repl.stop();
                if drop_in_callback {
                    drop(repl);
                    events_tx.send("dropped").unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(20)).unwrap();
                } else {
                    *callback_owner.lock().unwrap() = Some(repl);
                }
                events_tx.send("stop returned").unwrap();
            } else if matches!(state, ReplicatorState::Stopped(_)) {
                events_tx.send("stopped").unwrap();
            }
        });
        *owner.lock().unwrap() = Some(Replicator::new(&db, &url, params).unwrap());
        owner
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .start(false)
            .unwrap();
        if drop_in_callback {
            assert_eq!(
                events_rx.recv_timeout(Duration::from_secs(20)).unwrap(),
                "dropped"
            );
            assert!(released_rx.try_recv().is_err());
            resume_tx.send(()).unwrap();
        }
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(20)).unwrap(),
            "stop returned"
        );
        assert_eq!(
            events_rx.recv_timeout(Duration::from_secs(20)).unwrap(),
            "stopped"
        );
        if !drop_in_callback {
            let mut repl = owner.lock().unwrap().take().unwrap();
            repl.stop_and_wait().unwrap();
            repl.stop_and_wait().unwrap();
            assert!(repl.start(false).is_err());
            assert!(repl
                .restart(&db, "not-a-url", &ReplicatorAuthentication::None, false)
                .is_err());
        }
        released_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("callback captures were not reclaimed");
        assert!(owner.lock().unwrap().is_none());
    }
    drop(db);
    // Native ownership completion covers callbacks, not unrelated actor/runtime teardown.
    let deadline = Instant::now() + Duration::from_secs(20);
    while unsafe { couchbase_lite::ffi::c4_getObjectCount() } != initial_objects {
        assert!(
            Instant::now() < deadline,
            "native objects were not reclaimed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(runtime);
}
