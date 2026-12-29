//! High-level engine: ties together WAL, storage, index, and queries.
//!
//! Documents are stored as JSON blobs in the main `.cassette` file.
//! The WAL (`*.wal`) guarantees durability and atomicity.
//! The inverted index lives in memory and is rebuilt from the main file
//! on open, then kept in sync with mutations.

use crate::document::Document;
use crate::error::Result;
use crate::index::InvertedIndex;
use crate::query::{Query, QueryResult};
use crate::replication::ChangeFeed;
use crate::storage::Storage;
use crate::wal::{Wal, WalOp};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[cfg(feature = "tantivy-search")]
use crate::search::TantivySearch;

/// CassetteDB engine.
pub struct CassetteEngine {
    _db_path: PathBuf,
    wal: Wal,
    storage: Storage,
    docs: HashMap<String, Document>,
    index: InvertedIndex,
    change_feed: Option<ChangeFeed>,
    #[cfg(feature = "tantivy-search")]
    tantivy: Option<TantivySearch>,
}

impl CassetteEngine {
    /// Open (or create) a database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        let wal_path = path.with_extension("wal");
        let mut wal = Wal::open(&wal_path)?;
        let mut storage = Storage::open(path)?;

        let mut docs: HashMap<String, Document> = HashMap::new();
        let mut index = InvertedIndex::new();

        // Recover committed documents from WAL.
        if let Ok(iter) = wal.iter_committed() {
            for record in iter {
                let record = record?;
                match record.op {
                    WalOp::Insert | WalOp::Update => {
                        let doc: Document = serde_json::from_slice(&record.payload)?;
                        // Re-index: remove old, add new.
                        if let Some(old) = docs.get(&doc.id) {
                            index.remove_document(&doc.id, &old.data);
                        }
                        index.index_document(&doc.id, &doc.data);
                        docs.insert(doc.id.clone(), doc);
                    }
                    WalOp::Delete => {
                        if let Some(old) = docs.remove(&record.doc_id) {
                            index.remove_document(&record.doc_id, &old.data);
                        }
                    }
                    WalOp::TxEntry => {}
                }
            }
        }

        // If WAL was empty, try to load from main storage pages.
        if docs.is_empty() && storage.header().num_pages > 1 {
            let trailer_page = storage.read_page(storage.header().num_pages - 1).ok();
            if let Some(tp) = trailer_page {
                let len =
                    usize::from_le_bytes([tp[0], tp[1], tp[2], tp[3], tp[4], tp[5], tp[6], tp[7]]);
                if len > 0 {
                    let data_pages = storage.header().num_pages.saturating_sub(2) as usize;
                    if len > data_pages.saturating_mul(crate::storage::PAGE_SIZE) {
                        return Err(crate::error::CassetteError::Corrupt(
                            "Invalid storage payload length".into(),
                        ));
                    }
                    let pages_needed = len.div_ceil(crate::storage::PAGE_SIZE);
                    let mut payload = Vec::new();
                    for i in 1..=pages_needed {
                        let page = storage.read_page(i as u32).map_err(|_| {
                            crate::error::CassetteError::Corrupt("Missing storage data page".into())
                        })?;
                        payload.extend_from_slice(&page);
                    }
                    payload.truncate(len);
                    if let Ok(loaded) =
                        serde_json::from_slice::<HashMap<String, Document>>(&payload)
                    {
                        for (id, doc) in loaded {
                            index.index_document(&id, &doc.data);
                            docs.insert(id, doc);
                        }
                    }
                }
            }
        }

        // Initialize optional change feed.
        let repl_path = path.with_extension("repl");
        let change_feed = if repl_path.parent().map(|p| p.exists()).unwrap_or(true) {
            Some(ChangeFeed::open(&repl_path)?)
        } else {
            None
        };

        #[cfg(feature = "tantivy-search")]
        let tantivy = {
            let tantivy_path = path.with_extension("tantivy");
            Some(TantivySearch::open(&tantivy_path)?)
        };

        Ok(CassetteEngine {
            _db_path: path.to_path_buf(),
            wal,
            storage,
            docs,
            index,
            change_feed,
            #[cfg(feature = "tantivy-search")]
            tantivy,
        })
    }

    /// Insert a new document. Returns the assigned ID.
    pub fn insert(&mut self, mut doc: Document) -> Result<String> {
        if doc.id.is_empty() {
            doc = Document::new(doc.data);
        }
        let payload = serde_json::to_vec(&doc)?;
        let offset = self.wal.append_record(WalOp::Insert, &doc.id, &payload)?;
        self.wal.commit_record(offset)?;

        let old = self.docs.get(&doc.id).cloned();
        if let Some(ref old_doc) = old {
            self.index.remove_document(&doc.id, &old_doc.data);
        }
        self.index.index_document(&doc.id, &doc.data);
        self.docs.insert(doc.id.clone(), doc.clone());
        if old.is_none() {
            self.storage.increment_doc_count(1)?;
        }

        // Publish to change feed if enabled.
        if let Some(ref mut feed) = self.change_feed {
            feed.publish(WalOp::Insert, &doc.id, &payload)?;
        }

        // Index in Tantivy if enabled.
        #[cfg(feature = "tantivy-search")]
        if let Some(ref tantivy) = self.tantivy {
            if old.is_some() {
                tantivy.remove_document(&doc.id)?;
            }
            tantivy.index_document(&doc)?;
        }

        Ok(doc.id.clone())
    }

    /// Update an existing document by ID.
    pub fn update(&mut self, id: &str, data: serde_json::Value) -> Result<()> {
        let old = self
            .docs
            .get(id)
            .cloned()
            .ok_or_else(|| crate::error::CassetteError::NotFound(id.to_string()))?;
        let mut doc = old.clone();
        doc.data = data;
        let payload = serde_json::to_vec(&doc)?;
        let offset = self.wal.append_record(WalOp::Update, id, &payload)?;
        self.wal.commit_record(offset)?;

        self.index.remove_document(id, &old.data);
        self.index.index_document(id, &doc.data);
        self.docs.insert(id.to_string(), doc.clone());

        // Publish to change feed if enabled.
        if let Some(ref mut feed) = self.change_feed {
            feed.publish(WalOp::Update, id, &payload)?;
        }

        // Update Tantivy index if enabled.
        #[cfg(feature = "tantivy-search")]
        if let Some(ref tantivy) = self.tantivy {
            tantivy.remove_document(id)?;
            tantivy.index_document(&doc)?;
        }

        Ok(())
    }

    /// Delete a document by ID.
    pub fn delete(&mut self, id: &str) -> Result<()> {
        let old = self
            .docs
            .remove(id)
            .ok_or_else(|| crate::error::CassetteError::NotFound(id.to_string()))?;
        let offset = self.wal.append_record(WalOp::Delete, id, b"")?;
        self.wal.commit_record(offset)?;

        self.index.remove_document(id, &old.data);
        self.storage.increment_doc_count(-1)?;

        // Publish to change feed if enabled.
        if let Some(ref mut feed) = self.change_feed {
            feed.publish(WalOp::Delete, id, b"")?;
        }

        // Remove from Tantivy index if enabled.
        #[cfg(feature = "tantivy-search")]
        if let Some(ref tantivy) = self.tantivy {
            tantivy.remove_document(id)?;
        }

        Ok(())
    }

    /// Get a single document by ID.
    pub fn get(&self, id: &str) -> Option<&Document> {
        self.docs.get(id)
    }

    /// Execute a query.
    pub fn query(&self, q: &Query) -> QueryResult {
        let all: Vec<Document> = self.docs.values().cloned().collect();
        q.execute(&all, &self.index)
    }

    /// Full-text search shorthand.
    pub fn search(&self, term: &str) -> Vec<Document> {
        let ids = self.index.search(term);
        ids.into_iter()
            .filter_map(|id| self.docs.get(&id).cloned())
            .collect()
    }

    /// Compact the database: rewrite main file with current documents,
    /// then truncate the WAL.
    pub fn compact(&mut self) -> Result<()> {
        let payload = serde_json::to_vec(&self.docs)?;
        let pages_needed = payload.len().div_ceil(crate::storage::PAGE_SIZE);

        while (self.storage.header().num_pages as usize) < pages_needed + 2 {
            self.storage.allocate_page()?;
        }

        for (i, chunk) in payload.chunks(crate::storage::PAGE_SIZE).enumerate() {
            let mut page = vec![0u8; crate::storage::PAGE_SIZE];
            page[..chunk.len()].copy_from_slice(chunk);
            self.storage.write_page((i + 1) as u32, &page)?;
        }

        let mut trailer = vec![0u8; crate::storage::PAGE_SIZE];
        let len_bytes = payload.len().to_le_bytes();
        trailer[..len_bytes.len()].copy_from_slice(&len_bytes);
        let trailer_page = self.storage.header().num_pages - 1;
        self.storage.write_page(trailer_page, &trailer)?;

        self.wal.reset()?;

        // Optionally reset change feed.
        if let Some(ref mut feed) = self.change_feed {
            feed.reset()?;
        }

        Ok(())
    }

    /// Dump all documents as a JSON array.
    pub fn dump(&self) -> Result<String> {
        let arr: Vec<&Document> = self.docs.values().collect();
        Ok(serde_json::to_string_pretty(&arr)?)
    }

    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// Access the change feed if enabled.
    pub fn change_feed(&mut self) -> Option<&mut ChangeFeed> {
        self.change_feed.as_mut()
    }

    /// Advanced search via Tantivy (requires `tantivy-search` feature).
    #[cfg(feature = "tantivy-search")]
    pub fn tantivy_search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::search::SearchResult>> {
        match &self.tantivy {
            Some(t) => t.search(query, limit),
            None => Err(crate::error::CassetteError::Index(
                "Tantivy search not initialized".to_string(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn test_crud() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.cassette");
        let mut engine = CassetteEngine::open(&db_path).unwrap();

        let doc = Document::new(json!({"title": "Hello", "views": 42}));
        let id = engine.insert(doc).unwrap();
        assert_eq!(engine.doc_count(), 1);

        engine
            .update(&id, json!({"title": "World", "views": 100}))
            .unwrap();
        assert_eq!(engine.get(&id).unwrap().data["views"], 100);

        engine.delete(&id).unwrap();
        assert_eq!(engine.doc_count(), 0);
    }

    #[test]
    fn test_insert_same_id_replaces_search_index() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.cassette");
        let mut engine = CassetteEngine::open(&db_path).unwrap();

        let mut first = Document::new(json!({"title": "alpha"}));
        first.id = "shared".to_string();
        engine.insert(first).unwrap();

        let mut second = Document::new(json!({"title": "beta"}));
        second.id = "shared".to_string();
        engine.insert(second).unwrap();

        assert_eq!(engine.doc_count(), 1);
        assert!(engine.search("alpha").is_empty());
        assert_eq!(engine.search("beta").len(), 1);
    }

    #[test]
    fn test_query_and_search() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.cassette");
        let mut engine = CassetteEngine::open(&db_path).unwrap();

        engine
            .insert(Document::new(json!({"name": "Alice", "age": 30})))
            .unwrap();
        engine
            .insert(Document::new(json!({"name": "Bob", "age": 25})))
            .unwrap();
        engine
            .insert(Document::new(json!({"name": "Charlie", "age": 35})))
            .unwrap();

        let q = Query::parse("age > 28").unwrap();
        let res = engine.query(&q);
        assert_eq!(res.count, 2);

        let q2 = Query::parse("search(\"alice\")").unwrap();
        let res2 = engine.query(&q2);
        assert_eq!(res2.count, 1);
    }

    #[test]
    fn test_compact_reopen_after_growth_and_shrink() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.cassette");
        let mut engine = CassetteEngine::open(&db_path).unwrap();

        let large_id = engine
            .insert(Document::new(
                json!({"value": "x".repeat(crate::storage::PAGE_SIZE + 100)}),
            ))
            .unwrap();
        engine.compact().unwrap();
        drop(engine);

        let mut engine = CassetteEngine::open(&db_path).unwrap();
        assert!(engine.get(&large_id).is_some());
        engine.delete(&large_id).unwrap();
        let small_id = engine
            .insert(Document::new(json!({"value": "small"})))
            .unwrap();
        engine.compact().unwrap();
        drop(engine);

        let engine = CassetteEngine::open(&db_path).unwrap();
        assert_eq!(engine.doc_count(), 1);
        assert!(engine.get(&large_id).is_none());
        assert_eq!(engine.get(&small_id).unwrap().data["value"], "small");
    }

    #[test]
    fn test_reopen_rejects_impossible_storage_length() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.cassette");
        let mut storage = Storage::open(&db_path).unwrap();
        storage.allocate_page().unwrap();
        let mut trailer = vec![0u8; crate::storage::PAGE_SIZE];
        let len = usize::MAX.to_le_bytes();
        trailer[..len.len()].copy_from_slice(&len);
        storage.write_page(1, &trailer).unwrap();
        drop(storage);

        assert!(matches!(
            CassetteEngine::open(&db_path),
            Err(crate::error::CassetteError::Corrupt(_))
        ));
    }

    #[test]
    fn test_change_feed_integration() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.cassette");
        let mut engine = CassetteEngine::open(&db_path).unwrap();

        let doc = Document::new(json!({"test": "feed"}));
        engine.insert(doc).unwrap();

        // Change feed should be initialized.
        assert!(engine.change_feed().is_some());
    }
}
