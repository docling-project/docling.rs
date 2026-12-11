//! The server's own state: settings, collections, the per-collection file
//! index, webhooks and their delivery log (#1359).
//!
//! It is a small key-value table — `(kind, id) → JSON` — kept in the same
//! database as the documents (`rag_meta` in SQLite and Postgres, a map in
//! the memory store). The typed layers on top ([`crate::settings`],
//! [`crate::collections`], [`crate::watch`], [`crate::webhooks`]) own the
//! shapes; this trait only stores them. Phase 2 (#1358) moves documents into
//! a separate metadata store with this table, and nothing here changes.

use crate::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::RwLock;

/// Key-value persistence for server state, grouped by `kind`.
#[async_trait]
pub trait MetaStore: Send + Sync {
    /// Create the table if it does not exist. Safe to call repeatedly.
    async fn meta_migrate(&self) -> Result<()>;

    /// Insert or replace one entry.
    async fn meta_put(&self, kind: &str, id: &str, value: &Value) -> Result<()>;

    /// One entry, if present.
    async fn meta_get(&self, kind: &str, id: &str) -> Result<Option<Value>>;

    /// Every entry of a kind, ordered by id.
    async fn meta_list(&self, kind: &str) -> Result<Vec<(String, Value)>>;

    /// Delete one entry; deleting an unknown one is not an error.
    async fn meta_delete(&self, kind: &str, id: &str) -> Result<()>;

    /// Delete every entry of a kind.
    async fn meta_delete_kind(&self, kind: &str) -> Result<()>;
}

/// The memory backend's table: kind → id → value.
#[derive(Default)]
pub struct MemoryMeta {
    map: RwLock<BTreeMap<String, BTreeMap<String, Value>>>,
}

impl MemoryMeta {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl MetaStore for MemoryMeta {
    async fn meta_migrate(&self) -> Result<()> {
        Ok(())
    }

    async fn meta_put(&self, kind: &str, id: &str, value: &Value) -> Result<()> {
        self.map
            .write()
            .unwrap()
            .entry(kind.to_string())
            .or_default()
            .insert(id.to_string(), value.clone());
        Ok(())
    }

    async fn meta_get(&self, kind: &str, id: &str) -> Result<Option<Value>> {
        Ok(self
            .map
            .read()
            .unwrap()
            .get(kind)
            .and_then(|m| m.get(id))
            .cloned())
    }

    async fn meta_list(&self, kind: &str) -> Result<Vec<(String, Value)>> {
        Ok(self
            .map
            .read()
            .unwrap()
            .get(kind)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default())
    }

    async fn meta_delete(&self, kind: &str, id: &str) -> Result<()> {
        if let Some(m) = self.map.write().unwrap().get_mut(kind) {
            m.remove(id);
        }
        Ok(())
    }

    async fn meta_delete_kind(&self, kind: &str) -> Result<()> {
        self.map.write().unwrap().remove(kind);
        Ok(())
    }
}

/// Read a typed entry, `None` when absent or unreadable (a shape that no
/// longer parses is treated as missing rather than failing the server).
pub async fn get_typed<T: serde::de::DeserializeOwned>(
    meta: &dyn MetaStore,
    kind: &str,
    id: &str,
) -> Result<Option<T>> {
    Ok(meta
        .meta_get(kind, id)
        .await?
        .and_then(|v| serde_json::from_value(v).ok()))
}

/// Every readable typed entry of a kind.
pub async fn list_typed<T: serde::de::DeserializeOwned>(
    meta: &dyn MetaStore,
    kind: &str,
) -> Result<Vec<T>> {
    Ok(meta
        .meta_list(kind)
        .await?
        .into_iter()
        .filter_map(|(_, v)| serde_json::from_value(v).ok())
        .collect())
}

/// Store a typed entry.
pub async fn put_typed<T: serde::Serialize>(
    meta: &dyn MetaStore,
    kind: &str,
    id: &str,
    value: &T,
) -> Result<()> {
    meta.meta_put(kind, id, &serde_json::to_value(value)?).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn memory_meta_round_trips_by_kind() {
        let m = MemoryMeta::new();
        m.meta_put("a", "2", &json!({"x": 2})).await.unwrap();
        m.meta_put("a", "1", &json!({"x": 1})).await.unwrap();
        m.meta_put("b", "1", &json!(true)).await.unwrap();
        let ids: Vec<String> = m
            .meta_list("a")
            .await
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(ids, ["1", "2"]);
        m.meta_delete("a", "1").await.unwrap();
        assert!(m.meta_get("a", "1").await.unwrap().is_none());
        m.meta_delete_kind("a").await.unwrap();
        assert!(m.meta_list("a").await.unwrap().is_empty());
        assert_eq!(m.meta_get("b", "1").await.unwrap(), Some(json!(true)));
    }
}
