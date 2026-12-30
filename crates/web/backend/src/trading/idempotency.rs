//! The idempotency-storage boundary of the trading logic and its two implementations.

use std::future::Future;
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

/// The idempotency-storage boundary of the trading logic. Two methods, mirroring the
/// two free functions of the `db` crate the trading code calls: `claim` reserves a key
/// (or reports the record stored under it) and `store_response` records the outcome.
pub trait IdempotencyStore: Send + Sync {
    /// Reserve `key` for `request_hash`, or return the record already stored under it.
    fn claim(
        &self,
        key: &str,
        request_hash: Option<&str>,
    ) -> impl Future<Output = Result<db::IdempotencyClaim, sqlx::Error>> + Send;

    /// Record the outcome of the order reserved under `key`.
    fn store_response(
        &self,
        key: &str,
        status: &str,
        response: serde_json::Value,
    ) -> impl Future<Output = Result<(), sqlx::Error>> + Send;
}

/// Production store: the `idempotency_keys` table in PostgreSQL.
pub struct DbIdempotencyStore {
    pool: sqlx::PgPool,
}

impl DbIdempotencyStore {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

impl IdempotencyStore for DbIdempotencyStore {
    fn claim(
        &self,
        key: &str,
        request_hash: Option<&str>,
    ) -> impl Future<Output = Result<db::IdempotencyClaim, sqlx::Error>> + Send {
        db::claim_idempotency_key(&self.pool, key, request_hash)
    }

    fn store_response(
        &self,
        key: &str,
        status: &str,
        response: serde_json::Value,
    ) -> impl Future<Output = Result<(), sqlx::Error>> + Send {
        db::update_idempotency_key_response(&self.pool, key, status, response)
    }
}

/// Test store with the same semantics as the database: `claim` on a new key
/// inserts a `processing` record and returns `Inserted`; a second claim
/// returns `Existing(record)`. `store_response` overwrites status and
/// response. Both can be told to fail to exercise the failure paths.
#[cfg(test)]
pub(crate) struct InMemoryIdempotencyStore {
    records: Mutex<HashMap<String, db::IdempotencyRecord>>,
    fail_claims: Mutex<bool>,
    fail_stores: Mutex<bool>,
}

/// A shared store is a store (tests hold the fake behind an `Arc` so they can
/// inspect it while `Trading` owns it).
#[cfg(test)]
impl<T: IdempotencyStore + ?Sized> IdempotencyStore for Arc<T> {
    fn claim(
        &self,
        key: &str,
        request_hash: Option<&str>,
    ) -> impl Future<Output = Result<db::IdempotencyClaim, sqlx::Error>> + Send {
        (**self).claim(key, request_hash)
    }

    fn store_response(
        &self,
        key: &str,
        status: &str,
        response: serde_json::Value,
    ) -> impl Future<Output = Result<(), sqlx::Error>> + Send {
        (**self).store_response(key, status, response)
    }
}

#[cfg(test)]
impl Default for InMemoryIdempotencyStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl InMemoryIdempotencyStore {
    pub(crate) fn new() -> Self {
        Self {
            records: Mutex::new(HashMap::new()),
            fail_claims: Mutex::new(false),
            fail_stores: Mutex::new(false),
        }
    }

    /// Make every later `claim` return an error.
    pub(crate) fn fail_claims(&self, fail: bool) {
        *self.fail_claims.lock().unwrap() = fail;
    }

    /// Make every later `store_response` return an error.
    pub(crate) fn fail_stores(&self, fail: bool) {
        *self.fail_stores.lock().unwrap() = fail;
    }

    /// The record stored under `key`, if any.
    pub(crate) fn record(&self, key: &str) -> Option<db::IdempotencyRecord> {
        self.records.lock().unwrap().get(key).cloned()
    }
}

#[cfg(test)]
impl IdempotencyStore for InMemoryIdempotencyStore {
    fn claim(
        &self,
        key: &str,
        request_hash: Option<&str>,
    ) -> impl Future<Output = Result<db::IdempotencyClaim, sqlx::Error>> + Send {
        let result = if *self.fail_claims.lock().unwrap() {
            Err(sqlx::Error::PoolClosed)
        } else {
            let mut records = self.records.lock().unwrap();
            match records.get(key) {
                Some(record) => Ok(db::IdempotencyClaim::Existing(record.clone())),
                None => {
                    records.insert(
                        key.to_string(),
                        db::IdempotencyRecord {
                            status: "processing".to_string(),
                            request_hash: request_hash.map(str::to_string),
                            response: None,
                        },
                    );
                    Ok(db::IdempotencyClaim::Inserted)
                }
            }
        };
        std::future::ready(result)
    }

    fn store_response(
        &self,
        key: &str,
        status: &str,
        response: serde_json::Value,
    ) -> impl Future<Output = Result<(), sqlx::Error>> + Send {
        let result = if *self.fail_stores.lock().unwrap() {
            Err(sqlx::Error::PoolClosed)
        } else {
            let mut records = self.records.lock().unwrap();
            // Like the production UPDATE ... WHERE key: a key nobody claimed
            // updates no row and is not an error.
            if let Some(record) = records.get_mut(key) {
                record.status = status.to_string();
                record.response = Some(response);
            }
            Ok(())
        };
        std::future::ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claim_on_a_new_key_is_inserted_and_keeps_the_hash() {
        let store = InMemoryIdempotencyStore::new();
        let claim = store.claim("k1", Some("h1")).await.unwrap();
        assert!(matches!(claim, db::IdempotencyClaim::Inserted));
        let record = store.record("k1").expect("key was claimed");
        assert_eq!(record.status, "processing");
        assert_eq!(record.request_hash.as_deref(), Some("h1"));
        assert_eq!(record.response, None);
    }

    #[tokio::test]
    async fn claim_on_an_existing_key_returns_the_stored_record() {
        let store = InMemoryIdempotencyStore::new();
        store.claim("k1", Some("h1")).await.unwrap();
        store
            .store_response("k1", "failed", serde_json::json!({"a": 1}))
            .await
            .unwrap();

        let claim = store.claim("k1", Some("h2")).await.unwrap();
        match claim {
            db::IdempotencyClaim::Existing(record) => {
                assert_eq!(record.status, "failed");
                assert_eq!(record.request_hash.as_deref(), Some("h1"));
                assert_eq!(record.response, Some(serde_json::json!({"a": 1})));
            }
            db::IdempotencyClaim::Inserted => panic!("existing key claimed as inserted"),
        }
    }

    #[tokio::test]
    async fn claim_without_a_hash_stores_none() {
        let store = InMemoryIdempotencyStore::new();
        store.claim("k1", None).await.unwrap();
        assert_eq!(store.record("k1").unwrap().request_hash, None);
    }

    #[tokio::test]
    async fn store_response_overwrites_status_and_response() {
        let store = InMemoryIdempotencyStore::new();
        store.claim("k1", Some("h1")).await.unwrap();
        store
            .store_response("k1", "completed", serde_json::json!({"type":"x"}))
            .await
            .unwrap();
        store
            .store_response("k1", "failed", serde_json::json!({"type":"y"}))
            .await
            .unwrap();
        let record = store.record("k1").unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.response, Some(serde_json::json!({"type":"y"})));
    }

    #[tokio::test]
    async fn a_told_to_fail_claim_returns_an_error_and_stores_nothing() {
        let store = InMemoryIdempotencyStore::new();
        store.fail_claims(true);
        assert!(store.claim("k1", Some("h1")).await.is_err());
        assert!(store.record("k1").is_none());
    }

    #[tokio::test]
    async fn a_told_to_fail_store_returns_an_error_and_keeps_the_old_record() {
        let store = InMemoryIdempotencyStore::new();
        store.claim("k1", Some("h1")).await.unwrap();
        store.fail_stores(true);
        assert!(
            store
                .store_response("k1", "failed", serde_json::json!({}))
                .await
                .is_err()
        );
        assert_eq!(store.record("k1").unwrap().status, "processing");
    }

    #[test]
    fn record_of_an_unknown_key_is_none() {
        let store = InMemoryIdempotencyStore::new();
        assert!(store.record("nope").is_none());
    }
}
