mod callbacks;
#[cfg(feature = "use-tokio-websocket")]
mod tokio_socket;

use crate::{
    error::{c4error_init, Error, Result},
    ffi::{
        c4address_fromURL, c4repl_free, c4repl_getStatus, c4repl_new, c4repl_retry, c4repl_start,
        c4repl_stop, kC4DefaultCollectionSpec, C4Address, C4CollectionSpec, C4DocumentEnded,
        C4Progress, C4ReplicationCollection, C4Replicator, C4ReplicatorActivityLevel,
        C4ReplicatorMode, C4ReplicatorParameters, C4ReplicatorStatus, C4RevisionFlags, C4String,
        FLDict, FLSliceResult,
    },
    Database,
};
use callbacks::Callbacks;
use log::trace;
use std::{mem::MaybeUninit, num::NonZero, ptr, ptr::NonNull, str, sync::Once};

/// Replicator of database
pub struct Replicator {
    inner: NonNull<C4Replicator>,
    callbacks: Option<Callbacks>,
    mode: ReplicatorMode,
    heartbeat_secs: Option<i32>,
}

/// Parameters describing a replication, used when creating `Replicator`
pub struct ReplicatorParameters<StateCallback, DocumentsEndedCallback, ValidationF> {
    validation_cb: ValidationF,
    state_changed_callback: StateCallback,
    documents_ended_callback: DocumentsEndedCallback,
    auth: ReplicatorAuthentication,
    mode: ReplicatorMode,
    heartbeat_interval: Option<NonZero<u32>>,
}

#[derive(Clone, Copy)]
struct ReplicatorMode {
    push: C4ReplicatorMode,
    pull: C4ReplicatorMode,
}

impl<SC, DEC, V> ReplicatorParameters<SC, DEC, V> {
    #[inline]
    pub fn with_auth(self, auth: ReplicatorAuthentication) -> Self {
        Self { auth, ..self }
    }
    /// Set the interval, in seconds, between WebSocket keepalive pings.
    /// The default is 300 seconds; a Pong must arrive within 10 seconds.
    /// Values above `i32::MAX` are rejected when creating the replicator.
    #[inline]
    pub fn with_heartbeat_interval(self, seconds: NonZero<u32>) -> Self {
        Self {
            heartbeat_interval: Some(seconds),
            ..self
        }
    }
    /// Set callback that can reject incoming revisions.
    /// Arguments: collection_name, doc_id, rev_id, rev_flags, doc_body.
    /// It should return false to reject document.
    #[inline]
    pub fn with_validation_func<ValidationF>(
        self,
        validation_cb: ValidationF,
    ) -> ReplicatorParameters<SC, DEC, ValidationF>
    where
        ValidationF: ReplicatorValidationFunction,
    {
        ReplicatorParameters {
            validation_cb,
            state_changed_callback: self.state_changed_callback,
            documents_ended_callback: self.documents_ended_callback,
            auth: self.auth,
            mode: self.mode,
            heartbeat_interval: self.heartbeat_interval,
        }
    }
    /// Set callback to reports back change of replicator state
    #[inline]
    pub fn with_state_changed_callback<StateCallback>(
        self,
        state_changed_callback: StateCallback,
    ) -> ReplicatorParameters<StateCallback, DEC, V>
    where
        StateCallback: ReplicatorStatusChangedCallback,
    {
        ReplicatorParameters {
            validation_cb: self.validation_cb,
            state_changed_callback,
            documents_ended_callback: self.documents_ended_callback,
            auth: self.auth,
            mode: self.mode,
            heartbeat_interval: self.heartbeat_interval,
        }
    }
    /// Set callback to reports about the replication status of documents
    #[inline]
    pub fn with_documents_ended_callback<DocumentsEndedCallback>(
        self,
        documents_ended_callback: DocumentsEndedCallback,
    ) -> ReplicatorParameters<SC, DocumentsEndedCallback, V>
    where
        DocumentsEndedCallback: ReplicatorDocumentsEndedCallback,
    {
        ReplicatorParameters {
            validation_cb: self.validation_cb,
            state_changed_callback: self.state_changed_callback,
            documents_ended_callback,
            auth: self.auth,
            mode: self.mode,
            heartbeat_interval: self.heartbeat_interval,
        }
    }
    /// Set push mode (from db to remote/other db)
    #[inline]
    pub fn with_push_mode(self, push: C4ReplicatorMode) -> Self {
        Self {
            mode: ReplicatorMode {
                push,
                pull: self.mode.pull,
            },
            ..self
        }
    }
    /// Set pull mode (from db to remote/other db)
    #[inline]
    pub fn with_pull_mode(self, pull: C4ReplicatorMode) -> Self {
        Self {
            mode: ReplicatorMode {
                pull,
                push: self.mode.push,
            },
            ..self
        }
    }
}

impl Default
    for ReplicatorParameters<
        fn(ReplicatorState),
        fn(bool, &mut dyn Iterator<Item = &C4DocumentEnded>),
        fn(C4String, C4String, C4String, C4RevisionFlags, FLDict) -> bool,
    >
{
    fn default() -> Self {
        Self {
            validation_cb: |_coll_name, _doc_id, _rev_id, _rev_flags, _body| true,
            state_changed_callback: |_repl_state| {},
            documents_ended_callback: |_pushing, _doc_iter| {},
            auth: ReplicatorAuthentication::None,
            heartbeat_interval: None,
            mode: ReplicatorMode {
                push: C4ReplicatorMode::kC4Continuous,
                pull: C4ReplicatorMode::kC4Continuous,
            },
        }
    }
}

#[derive(Clone)]
pub enum ReplicatorAuthentication {
    SessionToken(Box<str>),
    Basic {
        username: Box<str>,
        password: Box<str>,
    },
    None,
}

/// it should be safe to call replicator API from any thread
/// according to <https://github.com/couchbase/couchbase-lite-core/wiki/Thread-Safety>
unsafe impl Send for Replicator {}

impl Drop for Replicator {
    fn drop(&mut self) {
        trace!("repl drop {:?}", self.inner.as_ptr());
        unsafe {
            // c4repl_free releases our reference without stopping replication.
            c4repl_stop(self.inner.as_ptr());
            c4repl_free(self.inner.as_ptr());
        }
    }
}

macro_rules! define_trait_alias {
    ($alias:ident, $($tt:tt)+) => {
        pub trait $alias: $($tt)+ {}
        impl<T> $alias for T where T: $($tt)+ {}
    };
}

define_trait_alias!(ReplicatorValidationFunction, FnMut(C4CollectionSpec, C4String, C4String, C4RevisionFlags, FLDict) -> bool + Send + 'static);
define_trait_alias!(
    ReplicatorStatusChangedCallback,
    FnMut(ReplicatorState) + Send + 'static
);
define_trait_alias!(
    ReplicatorDocumentsEndedCallback,
    FnMut(bool, &mut dyn Iterator<Item = &C4DocumentEnded>) + Send + 'static
);

impl Replicator {
    /// # Arguments
    /// * `url` - should be something like "ws://192.168.1.132:4984/demo/"
    /// * `params` - parameters of replicator
    pub fn new<StateCallback, DocumentsEndedCallback, ValidationF>(
        db: &Database,
        url: &str,
        params: ReplicatorParameters<StateCallback, DocumentsEndedCallback, ValidationF>,
    ) -> Result<Self>
    where
        ValidationF: ReplicatorValidationFunction,
        StateCallback: ReplicatorStatusChangedCallback,
        DocumentsEndedCallback: ReplicatorDocumentsEndedCallback,
    {
        let heartbeat_secs = params
            .heartbeat_interval
            .map(|seconds| {
                i32::try_from(seconds.get()).map_err(|_| {
                    Error::LogicError("heartbeat interval exceeds i32::MAX seconds".into())
                })
            })
            .transpose()?;
        let callbacks = Callbacks::new(
            params.validation_cb,
            params.state_changed_callback,
            params.documents_ended_callback,
        );
        Replicator::do_new(
            db,
            url,
            &params.auth,
            callbacks,
            params.mode,
            heartbeat_secs,
        )
    }

    /// starts database replication
    /// * `reset` - If true, the replicator will reset its checkpoint and start replication from the beginning.
    pub fn start(&mut self, reset: bool) -> Result<()> {
        unsafe { c4repl_start(self.inner.as_ptr(), reset) };
        let status: ReplicatorState = self.status().into();
        if let ReplicatorState::Stopped(err) = status {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// Full recreation of database replicator except callbacks,
    ///
    /// * `url`   - new url
    /// * `auth`  - new auth information
    /// * `reset` - If true, the replicator will reset its checkpoint and start replication from the beginning.
    pub fn restart(
        mut self,
        db: &Database,
        url: &str,
        auth: &ReplicatorAuthentication,
        reset: bool,
    ) -> Result<Self> {
        // Keep this pattern exhaustive so field changes require reviewing restart.
        let Replicator {
            inner: _,
            callbacks,
            mode,
            heartbeat_secs,
        } = &mut self;
        let callbacks = callbacks.take().expect("replicator callbacks missing");
        let mode = *mode;
        let heartbeat_secs = *heartbeat_secs;
        // stop and delete old replicator
        drop(self);
        let mut repl = Replicator::do_new(db, url, auth, callbacks, mode, heartbeat_secs)?;
        repl.start(reset)?;
        Ok(repl)
    }

    /// Tells a replicator that's in the offline state to reconnect immediately.
    /// return `true` if the replicator will reconnect, `false` if it won't.
    pub fn retry(&mut self) -> Result<bool> {
        trace!("repl retry {:?}", self.inner.as_ptr());
        let mut c4err = c4error_init();
        let will_reconnect = unsafe { c4repl_retry(self.inner.as_ptr(), &mut c4err) };
        if c4err.code == 0 {
            Ok(will_reconnect)
        } else {
            Err(c4err.into())
        }
    }

    fn do_new(
        db: &Database,
        url: &str,
        auth: &ReplicatorAuthentication,
        callbacks: Callbacks,
        mode: ReplicatorMode,
        heartbeat_secs: Option<i32>,
    ) -> Result<Self> {
        use consts::*;

        let mut remote_addr = MaybeUninit::<C4Address>::uninit();
        let mut db_name = C4String::default();
        if !unsafe { c4address_fromURL(url.into(), remote_addr.as_mut_ptr(), &mut db_name) } {
            return Err(Error::LogicError(format!("Can not parse URL {url}").into()));
        }
        let remote_addr = unsafe { remote_addr.assume_init() };

        let options_dict: FLSliceResult = match auth {
            ReplicatorAuthentication::SessionToken(token) => serde_fleece::fleece!({
                kC4ReplicatorHeartbeatInterval: i64::from(heartbeat_secs.unwrap_or_default()),
                kC4ReplicatorOptionAuthentication: {
                    kC4ReplicatorAuthType: kC4AuthTypeSession,
                    kC4ReplicatorAuthToken: *token,
                }
            }),
            ReplicatorAuthentication::Basic { username, password } => {
                serde_fleece::fleece!({
                    kC4ReplicatorHeartbeatInterval: i64::from(heartbeat_secs.unwrap_or_default()),
                    kC4ReplicatorOptionAuthentication: {
                        kC4ReplicatorAuthType: kC4AuthTypeBasic,
                        kC4ReplicatorAuthUserName: *username,
                        kC4ReplicatorAuthPassword: *password
                    }
                })
            }
            ReplicatorAuthentication::None => serde_fleece::fleece!({
                kC4ReplicatorHeartbeatInterval: i64::from(heartbeat_secs.unwrap_or_default())
            }),
        }?;

        let mut collect_opt = C4ReplicationCollection {
            collection: kC4DefaultCollectionSpec,
            push: mode.push,
            pull: mode.pull,
            optionsDictFleece: Default::default(),
            pushFilter: None,
            pullFilter: callbacks.validation(),
            callbackContext: callbacks.context_ptr(),
        };

        let repl_params = C4ReplicatorParameters {
            onStatusChanged: callbacks.status_changed(),
            onDocumentsEnded: callbacks.documents_ended(),
            onBlobProgress: None,
            propertyEncryptor: ptr::null_mut(),
            propertyDecryptor: ptr::null_mut(),
            callbackContext: callbacks.context_ptr(),
            socketFactory: ptr::null_mut(),
            optionsDictFleece: options_dict.as_fl_slice(),
            collections: &mut collect_opt,
            collectionCount: 1,
        };
        let mut c4err = c4error_init();
        let repl = unsafe {
            c4repl_new(
                db.inner.0.as_ptr(),
                remote_addr,
                db_name,
                repl_params,
                C4String::default(),
                &mut c4err,
            )
        };
        trace!("repl new result {repl:?}");
        let inner = NonNull::new(repl).ok_or_else(|| Error::from(c4err))?;
        Ok(Replicator {
            inner,
            callbacks: Some(callbacks),
            heartbeat_secs,
            mode,
        })
    }
    #[inline]
    pub fn stop(&mut self) {
        trace!("repl stop {:?}", self.inner.as_ptr());
        unsafe { c4repl_stop(self.inner.as_ptr()) };
    }
    #[inline]
    pub fn state(&self) -> ReplicatorState {
        self.status().into()
    }
    pub(crate) fn status(&self) -> C4ReplicatorStatus {
        unsafe { c4repl_getStatus(self.inner.as_ptr()) }
    }
}

/// Represents the current progress of a replicator.
/// The `units` fields should not be used directly, but divided (`unitsCompleted`/`unitsTotal`)
/// to give a _very_ approximate progress fraction.
pub type ReplicatorProgress = C4Progress;

/// The possible states of a replicator
#[derive(Debug)]
pub enum ReplicatorState {
    /// Finished, or got a fatal error.
    Stopped(Error),
    /// Offline, replication doesn't not work
    Offline,
    /// Connection is in progress.
    Connecting,
    /// Continuous replicator has caught up and is waiting for changes.
    Idle,
    ///< Connected and actively working.
    Busy(ReplicatorProgress),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DatabaseFlags;
    use std::sync::Arc;

    #[test]
    fn test_callback_released_when_replicator_creation_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_with_flags(&dir.path().join("repl.cblite2"), DatabaseFlags::CREATE)
            .unwrap();

        let context = Arc::new(());
        let captured = Arc::clone(&context);
        let params = ReplicatorParameters::default()
            .with_validation_func(|_: C4CollectionSpec, _, _, _, _| true)
            .with_state_changed_callback(move |_| {
                let _ = &captured;
            });
        assert!(Replicator::new(&db, "not-a-url", params).is_err());
        assert_eq!(Arc::strong_count(&context), 1);
    }

    #[test]
    fn test_callback_released_when_replicator_restart_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_with_flags(&dir.path().join("repl.cblite2"), DatabaseFlags::CREATE)
            .unwrap();

        let context = Arc::new(());
        let captured = Arc::clone(&context);
        let params = ReplicatorParameters::default()
            .with_validation_func(|_: C4CollectionSpec, _, _, _, _| true)
            .with_state_changed_callback(move |_| {
                let _ = &captured;
            });
        let repl = Replicator::new(&db, "ws://localhost:4984/db", params).unwrap();
        assert_eq!(Arc::strong_count(&context), 2);
        assert!(repl
            .restart(&db, "not-a-url", &ReplicatorAuthentication::None, false)
            .is_err());
        assert_eq!(Arc::strong_count(&context), 1);
    }
}

impl From<C4ReplicatorStatus> for ReplicatorState {
    #[inline]
    fn from(status: C4ReplicatorStatus) -> Self {
        match status.level {
            C4ReplicatorActivityLevel::kC4Stopped => ReplicatorState::Stopped(status.error.into()),
            C4ReplicatorActivityLevel::kC4Offline => ReplicatorState::Offline,
            C4ReplicatorActivityLevel::kC4Connecting => ReplicatorState::Connecting,
            C4ReplicatorActivityLevel::kC4Idle => ReplicatorState::Idle,
            C4ReplicatorActivityLevel::kC4Busy => ReplicatorState::Busy(status.progress),
            C4ReplicatorActivityLevel::kC4Stopping => ReplicatorState::Busy(status.progress),
        }
    }
}

#[allow(non_upper_case_globals)]
pub(crate) mod consts {
    macro_rules! define_const_str {
	($($name:ident,)+) => {
	    $(pub(crate) const $name: &'static str = match ($crate::ffi::$name).to_str() {
                Ok(x) => x,
                Err(_) => panic!("Invalid utf-8 constant"),
            };)*
	};
    }

    define_const_str!(
        kC4AuthTypeBasic,
        kC4AuthTypeSession,
        kC4ReplicatorAuthPassword,
        kC4ReplicatorAuthToken,
        kC4ReplicatorAuthType,
        kC4ReplicatorAuthUserName,
        kC4ReplicatorHeartbeatInterval,
        kC4ReplicatorOptionAuthentication,
    );

    #[cfg(feature = "use-tokio-websocket")]
    define_const_str!(
        kC4ReplicatorOptionExtraHeaders,
        kC4ReplicatorOptionCookies,
        kC4SocketOptionWSProtocols,
    );
}

static WEBSOCKET_IMPL: Once = Once::new();

#[cfg(feature = "use-couchbase-lite-websocket")]
pub(crate) fn init_builtin_socket_impl() {
    WEBSOCKET_IMPL.call_once(|| {
        unsafe { crate::ffi::C4RegisterBuiltInWebSocket() };
    });
}

#[cfg(feature = "use-tokio-websocket")]
pub(crate) fn init_tokio_socket_impl(handle: tokio::runtime::Handle) {
    WEBSOCKET_IMPL.call_once(|| {
        tokio_socket::c4socket_init(handle);
    });
}
