use crate::{
    collection::{CollectionHandle, CollectionSpec},
    document::{C4DocumentOwner, Document},
    error::{c4error_init, Error, Result},
    ffi::{
        c4coll_purgeDoc, c4coll_putDoc, c4db_beginTransaction, c4db_endTransaction,
        c4db_getSharedFleeceEncoder, c4doc_dictContainsBlobs, c4doc_getProperties, c4doc_update,
        C4DocContentLevel, C4DocPutRequest, C4ErrorCode, C4ErrorDomain, C4RevisionFlags, FLSlice,
        FLSliceResult, FLTrust, FLValue_AsDict, FLValue_FromData,
    },
    Database,
};
use log::error;
use serde_fleece::FlEncoderSession;
use std::{
    ops::Deref,
    ptr::{self, NonNull},
};

pub struct Transaction<'db> {
    db: &'db Database,
    finished: bool,
}

/// A collection selected for writes in a database-wide transaction
pub struct TransactionCollection<'tx, 'db> {
    tx: &'tx mut Transaction<'db>,
    handle: CollectionHandle,
}

impl TransactionCollection<'_, '_> {
    #[inline]
    pub fn spec(&self) -> &CollectionSpec {
        &self.handle.spec
    }
    #[inline]
    pub fn save(&mut self, doc: &mut Document) -> Result<()> {
        self.tx.main_save(doc, false, &self.handle)
    }
    #[inline]
    pub fn delete(&mut self, doc: &mut Document) -> Result<()> {
        self.tx.main_save(doc, true, &self.handle)
    }
    #[inline]
    pub fn purge_by_id(&mut self, doc_id: &str) -> Result<()> {
        self.tx.purge_in_collection(doc_id, &self.handle)
    }
}

impl<'db> Transaction<'db> {
    /// Selects one collection for writes within this transaction. A selected writer
    /// exclusively borrows the transaction, including its shared Fleece encoder.
    ///
    /// ```compile_fail,E0499
    /// # use couchbase_lite::{CollectionSpec, Transaction};
    /// # fn overlapping(tx: &mut Transaction<'_>) {
    /// let mut first = tx.collection(&CollectionSpec::default()).unwrap();
    /// let second = tx.collection(&CollectionSpec::new_with_default_scope("info")).unwrap();
    /// first.purge_by_id("one").unwrap();
    /// drop(second);
    /// # }
    /// ```
    pub fn collection<'tx>(
        &'tx mut self,
        spec: &CollectionSpec,
    ) -> Result<TransactionCollection<'tx, 'db>> {
        let handle = self
            .db
            .collection(spec)?
            .ok_or_else(|| {
                Error::LogicError(
                    format!("Collection {}.{} does not exist", spec.scope(), spec.name()).into(),
                )
            })?
            .handle;
        Ok(TransactionCollection { tx: self, handle })
    }

    fn default_handle(&self) -> Result<CollectionHandle> {
        self.db
            .default_collection()?
            .map(|collection| collection.handle)
            .ok_or_else(|| Error::LogicError("Default collection was deleted".into()))
    }
    pub(crate) fn new<'a>(db: &'a mut Database) -> Result<Transaction<'a>> {
        let mut c4err = c4error_init();
        if unsafe { c4db_beginTransaction(db.inner.0.as_ptr(), &mut c4err) } {
            Ok(Transaction {
                db,
                finished: false,
            })
        } else {
            Err(c4err.into())
        }
    }

    #[inline]
    pub fn commit(mut self) -> Result<()> {
        self.end_transaction(true)
    }

    fn end_transaction(&mut self, commit: bool) -> Result<()> {
        self.finished = true;
        let mut c4err = c4error_init();
        if unsafe { c4db_endTransaction(self.db.inner.0.as_ptr(), commit, &mut c4err) } {
            Ok(())
        } else {
            Err(c4err.into())
        }
    }

    pub fn save(&mut self, doc: &mut Document) -> Result<()> {
        let handle = self.default_handle()?;
        self.main_save(doc, false, &handle)
    }

    pub fn delete(&mut self, doc: &mut Document) -> Result<()> {
        let handle = self.default_handle()?;
        self.main_save(doc, true, &handle)
    }

    /// Removes all trace of a document and its revisions from the database.
    pub fn purge_by_id(&mut self, doc_id: &str) -> Result<()> {
        let handle = self.default_handle()?;
        self.purge_in_collection(doc_id, &handle)
    }

    fn purge_in_collection(&mut self, doc_id: &str, handle: &CollectionHandle) -> Result<()> {
        handle.check_valid()?;
        let mut c4err = c4error_init();
        if unsafe { c4coll_purgeDoc(handle.inner.as_ptr(), doc_id.into(), &mut c4err) } {
            Ok(())
        } else {
            Err(c4err.into())
        }
    }

    /// Borrows the database's shared Fleece encoder exclusively through this transaction.
    ///
    /// Finish the session before committing:
    /// ```compile_fail,E0505
    /// # fn committing(mut transaction: couchbase_lite::Transaction<'_>) {
    /// let session = transaction.shared_encoder_session().unwrap();
    /// transaction.commit().unwrap();
    /// drop(session);
    /// # }
    /// ```
    #[inline]
    pub fn shared_encoder_session(&mut self) -> Result<FlEncoderSession<'_>> {
        let enc = unsafe { c4db_getSharedFleeceEncoder(self.db.inner.0.as_ptr()) };
        NonNull::new(enc)
            .ok_or_else(|| Error::LogicError("c4db_getSharedFleeceEncoder return null".into()))
            .map(|enc| unsafe { FlEncoderSession::new(enc) })
    }

    fn main_save(
        &mut self,
        doc: &mut Document,
        deletion: bool,
        collection: &CollectionHandle,
    ) -> Result<()> {
        collection.check_valid()?;
        if doc
            .collection
            .as_ref()
            .is_some_and(|origin| origin.db.0 != self.db.inner.0)
        {
            return Err(Error::LogicError(
                format!("Document {} belongs to another database instance", doc.id()).into(),
            ));
        }
        if doc
            .collection
            .as_ref()
            .is_some_and(|origin| origin.inner != collection.inner)
        {
            return Err(Error::LogicError(
                format!("Document {} belongs to another collection", doc.id()).into(),
            ));
        }
        let encoded_body = if !deletion {
            doc.unsaved_body
                .as_ref()
                .map(|body| {
                    let encoder = self.shared_encoder_session()?;
                    serde_fleece::transcode_with_encoder(body.as_bytes(), encoder)
                        .map_err(Error::from)
                })
                .transpose()?
        } else {
            None
        };
        let loaded_body = if !deletion && doc.unsaved_body.is_none() {
            doc.inner
                .as_ref()
                .map(|current| current.load_body().map(|body| body.to_vec()))
                .transpose()?
        } else {
            None
        };
        if deletion && !doc.exists() {
            return Err(Error::LogicError(
                format!(
                    "Cannot delete a document that has not yet been saved, doc_id {}",
                    doc.id()
                )
                .into(),
            ));
        }
        let rev_flags = if deletion {
            C4RevisionFlags::kRevDeleted
        } else {
            let has_blobs = if let Some(body) = doc.unsaved_body.as_ref() {
                // Pending bodies use portable Fleece, without database-local shared keys
                let root = unsafe { FLValue_FromData(body.as_fl_slice(), FLTrust::kFLUntrusted) };
                unsafe { c4doc_dictContainsBlobs(FLValue_AsDict(root)) }
            } else {
                // load_body above ensures the selected revision's properties are available
                doc.inner.as_ref().is_some_and(|current| unsafe {
                    c4doc_dictContainsBlobs(c4doc_getProperties(current.0.as_ptr()))
                })
            };
            if has_blobs {
                C4RevisionFlags::kRevHasAttachments
            } else {
                C4RevisionFlags(0)
            }
        };
        let mut retry_doc: Option<C4DocumentOwner> = None;
        loop {
            let body = if !deletion {
                encoded_body
                    .as_ref()
                    .map(FLSliceResult::as_fl_slice)
                    .or_else(|| loaded_body.as_deref().map(Into::into))
                    .unwrap_or_default()
            } else {
                FLSlice::default()
            };
            let mut c4err = c4error_init();
            let new_doc = if let Some(current) = retry_doc.as_ref().or(doc.inner.as_ref()) {
                unsafe { c4doc_update(current.0.as_ptr(), body, rev_flags, &mut c4err) }
            } else {
                let rq = C4DocPutRequest {
                    body,
                    docID: doc.id().into(),
                    revFlags: rev_flags,
                    existingRevision: false,
                    allowConflict: false,
                    history: ptr::null(),
                    historyCount: 0,
                    save: true,
                    maxRevTreeDepth: 0,
                    remoteDBID: 0,
                    allocedBody: FLSliceResult::default(),
                    deltaCB: None,
                    deltaCBContext: ptr::null_mut(),
                    deltaSourceRevID: FLSlice::default(),
                };
                unsafe {
                    c4coll_putDoc(collection.inner.as_ptr(), &rq, ptr::null_mut(), &mut c4err)
                }
            };
            if new_doc.is_null()
                && !(c4err.domain == C4ErrorDomain::LiteCoreDomain
                    && c4err.code == C4ErrorCode::kC4ErrorConflict.0)
            {
                return Err(c4err.into());
            }
            if let Some(new_doc) = NonNull::new(new_doc) {
                doc.replace_c4doc(C4DocumentOwner(new_doc), collection);
                return Ok(());
            } else {
                retry_doc = match collection.get_doc(doc.id(), C4DocContentLevel::kDocGetCurrentRev)
                {
                    Ok(x) => Some(x),
                    Err(Error::C4Error(c4err))
                        if deletion
                            && c4err.domain == C4ErrorDomain::LiteCoreDomain
                            && c4err.code == C4ErrorCode::kC4ErrorNotFound.0 =>
                    {
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                };
            }
        }
    }
}

impl Deref for Transaction<'_> {
    type Target = Database;
    #[inline]
    fn deref(&self) -> &Database {
        self.db
    }
}

impl Drop for Transaction<'_> {
    #[inline]
    fn drop(&mut self) {
        if !self.finished {
            if let Err(err) = self.end_transaction(false) {
                error!("end_transaction failed: {err}");
            }
        }
    }
}
