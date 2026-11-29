//! The durable media catalogue (same SQLite schema as 3.0, so existing libraries open unchanged).
use crate::core::{new_id, now};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub struct Library {
    path: PathBuf,
    lock: Mutex<()>,
}

const SELECT: &str = "SELECT m.id,m.path,m.title,m.kind,m.site,m.url,m.owned,m.created,m.metadata,n.favorite,n.collection_id,n.display_title,c.name AS collection_name \
    FROM media m LEFT JOIN media_notes n ON n.media_id=m.id LEFT JOIN collections c ON c.id=n.collection_id";

impl Library {
    pub fn new(root: &Path) -> Library {
        Library { path: root.join("library.sqlite3"), lock: Mutex::new(()) }
    }
    fn db(&self) -> rusqlite::Result<Connection> {
        if let Some(parent) = self.path.parent() { let _ = std::fs::create_dir_all(parent); }
        let db = Connection::open(&self.path)?;
        db.busy_timeout(std::time::Duration::from_secs(15))?;
        db.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS media (id TEXT PRIMARY KEY,path TEXT UNIQUE,title TEXT,kind TEXT,site TEXT,url TEXT,owned INTEGER,created REAL,metadata TEXT);
            CREATE TABLE IF NOT EXISTS removed (path TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS collections (id TEXT PRIMARY KEY,name TEXT UNIQUE COLLATE NOCASE,created REAL);
            CREATE TABLE IF NOT EXISTS media_notes (media_id TEXT PRIMARY KEY REFERENCES media(id) ON DELETE CASCADE,favorite INTEGER NOT NULL DEFAULT 0,collection_id TEXT REFERENCES collections(id) ON DELETE SET NULL,display_title TEXT);")?;
        Ok(db)
    }
    fn public(row: &Row) -> rusqlite::Result<Value> {
        let path: String = row.get("path")?;
        let p = Path::new(&path);
        let meta = std::fs::metadata(p).ok().filter(|m| m.is_file());
        let metadata: String = row.get::<_, Option<String>>("metadata")?.unwrap_or_else(|| "{}".into());
        let display: Option<String> = row.get("display_title")?;
        let title: Option<String> = row.get("title")?;
        Ok(json!({
            "id": row.get::<_, String>("id")?, "path": path, "title": display.or(title).unwrap_or_default(),
            "kind": row.get::<_, Option<String>>("kind")?, "site": row.get::<_, Option<String>>("site")?,
            "url": row.get::<_, Option<String>>("url")?, "owned": row.get::<_, Option<i64>>("owned")?.unwrap_or(0) != 0,
            "created": row.get::<_, Option<f64>>("created")?, "metadata": serde_json::from_str::<Value>(&metadata).unwrap_or(json!({})),
            "exists": meta.is_some(), "size": meta.map(|m| m.len()).unwrap_or(0),
            "filename": p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            "favorite": row.get::<_, Option<i64>>("favorite")?.unwrap_or(0) != 0,
            "collection_id": row.get::<_, Option<String>>("collection_id")?, "collection_name": row.get::<_, Option<String>>("collection_name")?,
        }))
    }
    pub fn get(&self, id: &str) -> Option<Value> {
        let db = self.db().ok()?;
        db.query_row(&format!("{SELECT} WHERE m.id=?"), params![id], Self::public).optional().ok().flatten()
    }
    pub fn list(&self) -> Vec<Value> {
        let Ok(db) = self.db() else { return vec![] };
        let Ok(mut stmt) = db.prepare(&format!("{SELECT} ORDER BY m.created DESC,m.id")) else { return vec![] };
        stmt.query_map([], Self::public).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }
    pub fn add(&self, path: &Path, title: &str, kind: &str, site: &str, url: &str, owned: bool, metadata: Map<String, Value>, ignore_removed: bool) -> Result<Option<Value>, String> {
        let path = std::fs::canonicalize(path).map_err(|_| "The media file is missing.".to_string())?;
        let path_text = clean(&path);
        let id = {
            let _guard = self.lock.lock();
            let db = self.db().map_err(|e| e.to_string())?;
            if ignore_removed && db.query_row("SELECT path FROM removed WHERE path=?", params![path_text], |_| Ok(())).optional().map_err(|e| e.to_string())?.is_some() {
                return Ok(None);
            }
            db.execute("DELETE FROM removed WHERE path=?", params![path_text]).map_err(|e| e.to_string())?;
            let old: Option<(String, String)> = db.query_row("SELECT id,metadata FROM media WHERE path=?", params![path_text], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(|e| e.to_string())?;
            let mut merged = old.as_ref().and_then(|(_, m)| serde_json::from_str::<Map<String, Value>>(m).ok()).unwrap_or_default();
            merged.extend(metadata);
            let id = old.map(|(i, _)| i).unwrap_or_else(new_id);
            let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            db.execute("INSERT INTO media VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(path) DO UPDATE SET title=excluded.title,metadata=excluded.metadata",
                params![id, path_text, if title.is_empty() { stem } else { title.to_string() }, kind, site, url, owned as i64, now(), Value::Object(merged).to_string()])
                .map_err(|e| e.to_string())?;
            id
        };
        Ok(self.get(&id))
    }
    pub fn remove(&self, id: &str, delete_file: bool) -> Result<(), String> {
        let record = self.get(id).ok_or("Media not found.")?;
        if delete_file {
            if !record["owned"].as_bool().unwrap_or(false) {
                return Err("Imported originals cannot be deleted by DropDL. Remove the library reference instead.".into());
            }
            let _ = std::fs::remove_file(record["path"].as_str().unwrap_or(""));
        }
        let _guard = self.lock.lock();
        let db = self.db().map_err(|e| e.to_string())?;
        db.execute("DELETE FROM media WHERE id=?", params![id]).map_err(|e| e.to_string())?;
        db.execute("INSERT OR IGNORE INTO removed VALUES (?)", params![record["path"].as_str().unwrap_or("")]).map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn collections(&self) -> Vec<Value> {
        let Ok(db) = self.db() else { return vec![] };
        let Ok(mut stmt) = db.prepare("SELECT c.id,c.name,c.created,COUNT(n.media_id) FROM collections c LEFT JOIN media_notes n ON n.collection_id=c.id GROUP BY c.id ORDER BY c.name COLLATE NOCASE") else { return vec![] };
        stmt.query_map([], |r| Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "created": r.get::<_, Option<f64>>(2)?, "count": r.get::<_, i64>(3)?})))
            .map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }
    pub fn save_collection(&self, name: &str, id: Option<&str>) -> Result<Value, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 60 { return Err("Use a collection name between 1 and 60 characters.".into()); }
        let identity = {
            let _guard = self.lock.lock();
            let db = self.db().map_err(|e| e.to_string())?;
            let result = if let Some(id) = id {
                if db.query_row("SELECT id FROM collections WHERE id=?", params![id], |_| Ok(())).optional().map_err(|e| e.to_string())?.is_none() {
                    return Err("Collection not found.".into());
                }
                db.execute("UPDATE collections SET name=? WHERE id=?", params![name, id]).map(|_| id.to_string())
            } else {
                let count: i64 = db.query_row("SELECT COUNT(*) FROM collections", [], |r| r.get(0)).map_err(|e| e.to_string())?;
                if count >= 100 { return Err("Maximum 100 collections.".into()); }
                let id = new_id();
                db.execute("INSERT INTO collections VALUES (?,?,?)", params![id, name, now()]).map(|_| id)
            };
            result.map_err(|_| "A collection with this name already exists.".to_string())?
        };
        self.collections().into_iter().find(|c| c["id"] == identity).ok_or_else(|| "Collection not found.".into())
    }
    pub fn remove_collection(&self, id: &str) -> Result<(), String> {
        let _guard = self.lock.lock();
        let db = self.db().map_err(|e| e.to_string())?;
        if db.execute("DELETE FROM collections WHERE id=?", params![id]).map_err(|e| e.to_string())? == 0 { return Err("Collection not found.".into()); }
        Ok(())
    }
    pub fn organize(&self, ids: &[String], favorite: Option<bool>, collection: Option<Option<String>>, title: Option<String>) -> Result<Vec<Value>, String> {
        if ids.is_empty() || ids.len() > 500 { return Err("Choose 1 to 500 files.".into()); }
        if let Some(t) = &title { if ids.len() != 1 || t.trim().is_empty() || t.chars().count() > 200 { return Err("Use a display title between 1 and 200 characters for one file.".into()); } }
        {
            let _guard = self.lock.lock();
            let db = self.db().map_err(|e| e.to_string())?;
            if let Some(Some(c)) = &collection {
                if db.query_row("SELECT id FROM collections WHERE id=?", params![c], |_| Ok(())).optional().map_err(|e| e.to_string())?.is_none() { return Err("Collection not found.".into()); }
            }
            for id in ids {
                if db.query_row("SELECT id FROM media WHERE id=?", params![id], |_| Ok(())).optional().map_err(|e| e.to_string())?.is_none() { return Err("Media not found.".into()); }
            }
            for id in ids {
                db.execute("INSERT OR IGNORE INTO media_notes(media_id) VALUES (?)", params![id]).map_err(|e| e.to_string())?;
                if let Some(f) = favorite { db.execute("UPDATE media_notes SET favorite=? WHERE media_id=?", params![f as i64, id]).map_err(|e| e.to_string())?; }
                if let Some(c) = &collection { db.execute("UPDATE media_notes SET collection_id=? WHERE media_id=?", params![c, id]).map_err(|e| e.to_string())?; }
                if let Some(t) = &title { db.execute("UPDATE media_notes SET display_title=? WHERE media_id=?", params![t.trim(), id]).map_err(|e| e.to_string())?; }
            }
        }
        Ok(ids.iter().filter_map(|id| self.get(id)).collect())
    }
    pub fn cache_info(&self, id: &str, info: &Map<String, Value>) {
        let _guard = self.lock.lock();
        let Ok(db) = self.db() else { return };
        if let Ok(Some(meta)) = db.query_row("SELECT metadata FROM media WHERE id=?", params![id], |r| r.get::<_, String>(0)).optional() {
            let mut merged = serde_json::from_str::<Map<String, Value>>(&meta).unwrap_or_default();
            merged.extend(info.clone());
            let _ = db.execute("UPDATE media SET metadata=? WHERE id=?", params![Value::Object(merged).to_string(), id]);
        }
    }
    pub fn relink(&self, id: &str, path: &Path, info: Map<String, Value>) -> Result<Value, String> {
        let path = std::fs::canonicalize(path).map_err(|_| "The replacement file is missing.".to_string())?;
        let text = clean(&path);
        {
            let _guard = self.lock.lock();
            let db = self.db().map_err(|e| e.to_string())?;
            let (old_path, meta): (String, String) = db.query_row("SELECT path,metadata FROM media WHERE id=?", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional().map_err(|e| e.to_string())?.ok_or("Media not found.")?;
            if Path::new(&old_path).is_file() { return Err("Relink is only available for missing files.".into()); }
            if let Some(other) = db.query_row("SELECT id FROM media WHERE path=?", params![text], |r| r.get::<_, String>(0)).optional().map_err(|e| e.to_string())? {
                if other != id { return Err("This file is already in the library. Choose another file or use its existing entry.".into()); }
            }
            let mut merged = serde_json::from_str::<Map<String, Value>>(&meta).unwrap_or_default();
            merged.remove("job_id");
            let kind = info.get("kind").and_then(|v| v.as_str()).unwrap_or("video").to_string();
            merged.extend(info);
            db.execute("UPDATE media SET path=?,kind=?,owned=0,metadata=? WHERE id=?", params![text, kind, Value::Object(merged).to_string(), id]).map_err(|e| e.to_string())?;
            db.execute("DELETE FROM removed WHERE path=?", params![text]).map_err(|e| e.to_string())?;
        }
        self.get(id).ok_or_else(|| "Media not found.".into())
    }
}

/// Windows canonical paths come back as \\?\C:\...; store the plain form, as 3.0 did.
pub fn clean(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    text.strip_prefix(r"\\?\").map(|s| s.to_string()).unwrap_or(text)
}
