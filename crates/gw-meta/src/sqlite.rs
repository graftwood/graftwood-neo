//! SQLite-backed `MetaStore` for zero-config single-node persistence (Phase 1).
//!
//! Uses WAL mode and `BEGIN IMMEDIATE` transactions to enforce strict per-ref CAS
//! without losing durability across server restarts.

use std::path::Path;
use std::sync::Mutex;

use gw_core::{
    Cover, GwError, MetaStore, Oid, PackId, RefName, RefVersion, RefVersionId, RepoId, Result,
    VersionSeq,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SerializedDep {
    ref_name: String,
    seq: VersionSeq,
}

pub struct SqliteMetaStore {
    conn: Mutex<Connection>,
}

impl SqliteMetaStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path).map_err(sql_err)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS ref_heads (
                repo_id     TEXT NOT NULL,
                ref_name    TEXT NOT NULL,
                latest_seq  INTEGER NOT NULL,
                tip_oid     TEXT NOT NULL,
                PRIMARY KEY (repo_id, ref_name)
            );

            CREATE TABLE IF NOT EXISTS ref_versions (
                repo_id         TEXT NOT NULL,
                ref_name        TEXT NOT NULL,
                seq             INTEGER NOT NULL,
                tip_oid         TEXT NOT NULL,
                prev_oid        TEXT,
                pack_id         TEXT NOT NULL,
                causal_deps     TEXT NOT NULL,
                PRIMARY KEY (repo_id, ref_name, seq)
            );

            CREATE INDEX IF NOT EXISTS idx_ref_versions_tip
                ON ref_versions (repo_id, ref_name, tip_oid);

            CREATE TABLE IF NOT EXISTS covers (
                repo_id         TEXT NOT NULL,
                ref_name        TEXT NOT NULL,
                level           INTEGER NOT NULL,
                start_seq       INTEGER NOT NULL,
                end_seq         INTEGER NOT NULL,
                pack_id         TEXT NOT NULL,
                byte_size       INTEGER NOT NULL,
                object_count    INTEGER NOT NULL,
                PRIMARY KEY (repo_id, ref_name, level, start_seq, end_seq)
            );

            CREATE INDEX IF NOT EXISTS idx_covers_range
                ON covers (repo_id, ref_name, start_seq, end_seq);
            "#,
        )
        .map_err(sql_err)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

fn sql_err(e: rusqlite::Error) -> GwError {
    GwError::Storage(format!("sqlite error: {e}"))
}

fn parse_deps(json: &str) -> Result<Vec<RefVersionId>> {
    let raw: Vec<SerializedDep> =
        serde_json::from_str(json).map_err(|e| GwError::Storage(format!("json error: {e}")))?;
    raw.into_iter()
        .map(|d| {
            Ok(RefVersionId {
                ref_name: RefName::new(d.ref_name)?,
                seq: d.seq,
            })
        })
        .collect()
}

fn row_to_ref_version(row: &rusqlite::Row<'_>) -> rusqlite::Result<RefVersion> {
    let repo_id: String = row.get(0)?;
    let ref_name: String = row.get(1)?;
    let seq: i64 = row.get(2)?;
    let tip_oid: String = row.get(3)?;
    let prev_oid: Option<String> = row.get(4)?;
    let pack_id: String = row.get(5)?;
    let deps_json: String = row.get(6)?;

    let ref_name = RefName::new(ref_name).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let tip_oid = Oid::from_hex(tip_oid).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let prev_oid = match prev_oid {
        Some(p) => Some(Oid::from_hex(p).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e))
        })?),
        None => None,
    };
    let pack_id = PackId::from_hex(pack_id).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let causal_deps = parse_deps(&deps_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
    })?;

    Ok(RefVersion {
        repo_id: RepoId::new(repo_id),
        ref_name,
        seq: seq as VersionSeq,
        tip_oid,
        prev_oid,
        pack_id,
        causal_deps,
    })
}

impl MetaStore for SqliteMetaStore {
    fn append_ref_version(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        expected_prev_oid: Option<&Oid>,
        new_tip_oid: Oid,
        pack_id: PackId,
        byte_size: u64,
        object_count: u64,
        causal_deps: Vec<RefVersionId>,
    ) -> Result<RefVersion> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql_err)?;

        // Verify causal dependencies exist.
        for dep in &causal_deps {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM ref_versions WHERE repo_id = ?1 AND ref_name = ?2 AND seq = ?3",
                    params![repo_id.0, dep.ref_name.as_str(), dep.seq as i64],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            if exists.is_none() {
                return Err(GwError::MissingCausalDep(format!(
                    "{}/{}@{}",
                    repo_id, dep.ref_name, dep.seq
                )));
            }
        }

        // Check current head for CAS.
        let current: Option<(i64, String)> = tx
            .query_row(
                "SELECT latest_seq, tip_oid FROM ref_heads WHERE repo_id = ?1 AND ref_name = ?2",
                params![repo_id.0, ref_name.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?;

        let (next_seq, actual_tip) = match current {
            Some((seq, tip)) => (seq as VersionSeq + 1, Some(Oid::from_hex(tip)?)),
            None => (1, None),
        };

        if actual_tip.as_ref() != expected_prev_oid {
            return Err(GwError::CasConflict {
                repo_id: repo_id.clone(),
                ref_name: ref_name.clone(),
                expected: expected_prev_oid.cloned(),
                actual: actual_tip,
            });
        }

        let serialized_deps: Vec<SerializedDep> = causal_deps
            .iter()
            .map(|d| SerializedDep {
                ref_name: d.ref_name.as_str().to_string(),
                seq: d.seq,
            })
            .collect();
        let deps_json = serde_json::to_string(&serialized_deps)
            .map_err(|e| GwError::Storage(format!("json serialize error: {e}")))?;

        tx.execute(
            "INSERT INTO ref_heads (repo_id, ref_name, latest_seq, tip_oid)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(repo_id, ref_name) DO UPDATE
               SET latest_seq = excluded.latest_seq, tip_oid = excluded.tip_oid",
            params![
                repo_id.0,
                ref_name.as_str(),
                next_seq as i64,
                new_tip_oid.as_str()
            ],
        )
        .map_err(sql_err)?;

        tx.execute(
            "INSERT INTO ref_versions (repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                repo_id.0,
                ref_name.as_str(),
                next_seq as i64,
                new_tip_oid.as_str(),
                expected_prev_oid.map(|o| o.as_str()),
                pack_id.as_str(),
                deps_json
            ],
        )
        .map_err(sql_err)?;

        tx.execute(
            "INSERT INTO covers (repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count)
             VALUES (?1, ?2, 0, ?3, ?3, ?4, ?5, ?6)",
            params![
                repo_id.0,
                ref_name.as_str(),
                next_seq as i64,
                pack_id.as_str(),
                byte_size as i64,
                object_count as i64
            ],
        )
        .map_err(sql_err)?;

        tx.commit().map_err(sql_err)?;

        Ok(RefVersion {
            repo_id: repo_id.clone(),
            ref_name: ref_name.clone(),
            seq: next_seq,
            tip_oid: new_tip_oid,
            prev_oid: expected_prev_oid.cloned(),
            pack_id,
            causal_deps,
        })
    }

    fn get_latest_ref(&self, repo_id: &RepoId, ref_name: &RefName) -> Result<Option<RefVersion>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        conn.query_row(
            "SELECT v.repo_id, v.ref_name, v.seq, v.tip_oid, v.prev_oid, v.pack_id, v.causal_deps
             FROM ref_heads h
             JOIN ref_versions v
               ON v.repo_id = h.repo_id AND v.ref_name = h.ref_name AND v.seq = h.latest_seq
             WHERE h.repo_id = ?1 AND h.ref_name = ?2",
            params![repo_id.0, ref_name.as_str()],
            row_to_ref_version,
        )
        .optional()
        .map_err(sql_err)
    }

    fn get_ref_version(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        seq: VersionSeq,
    ) -> Result<Option<RefVersion>> {
        if seq == 0 {
            return Ok(None);
        }
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        conn.query_row(
            "SELECT repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps
             FROM ref_versions
             WHERE repo_id = ?1 AND ref_name = ?2 AND seq = ?3",
            params![repo_id.0, ref_name.as_str(), seq as i64],
            row_to_ref_version,
        )
        .optional()
        .map_err(sql_err)
    }

    fn find_version_by_tip_oid(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        tip_oid: &Oid,
    ) -> Result<Option<RefVersion>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        conn.query_row(
            "SELECT repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps
             FROM ref_versions
             WHERE repo_id = ?1 AND ref_name = ?2 AND tip_oid = ?3
             ORDER BY seq DESC
             LIMIT 1",
            params![repo_id.0, ref_name.as_str(), tip_oid.as_str()],
            row_to_ref_version,
        )
        .optional()
        .map_err(sql_err)
    }

    fn list_refs_with_prefix(&self, repo_id: &RepoId, prefix: &str) -> Result<Vec<RefVersion>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let like_pattern = format!("{prefix}%");
        let mut stmt = conn
            .prepare(
                "SELECT v.repo_id, v.ref_name, v.seq, v.tip_oid, v.prev_oid, v.pack_id, v.causal_deps
                 FROM ref_heads h
                 JOIN ref_versions v
                   ON v.repo_id = h.repo_id AND v.ref_name = h.ref_name AND v.seq = h.latest_seq
                 WHERE h.repo_id = ?1 AND h.ref_name LIKE ?2
                 ORDER BY h.ref_name ASC",
            )
            .map_err(sql_err)?;

        let rows = stmt
            .query_map(params![repo_id.0, like_pattern], row_to_ref_version)
            .map_err(sql_err)?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    fn put_cover(&self, cover: Cover) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        conn.execute(
            "INSERT OR IGNORE INTO covers
             (repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                cover.repo_id.0,
                cover.ref_name.as_str(),
                cover.level as i64,
                cover.start_seq as i64,
                cover.end_seq as i64,
                cover.pack_id.as_str(),
                cover.byte_size as i64,
                cover.object_count as i64,
            ],
        )
        .map_err(sql_err)?;
        Ok(())
    }

    fn list_covers_in_range(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        after_seq: VersionSeq,
        up_to_seq: VersionSeq,
    ) -> Result<Vec<Cover>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let mut stmt = conn
            .prepare(
                "SELECT repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count
                 FROM covers
                 WHERE repo_id = ?1 AND ref_name = ?2 AND end_seq > ?3 AND start_seq <= ?4
                 ORDER BY start_seq ASC, level DESC",
            )
            .map_err(sql_err)?;

        let rows = stmt
            .query_map(
                params![
                    repo_id.0,
                    ref_name.as_str(),
                    after_seq as i64,
                    up_to_seq as i64
                ],
                |r| {
                    let repo_id: String = r.get(0)?;
                    let ref_name: String = r.get(1)?;
                    let level: i64 = r.get(2)?;
                    let start_seq: i64 = r.get(3)?;
                    let end_seq: i64 = r.get(4)?;
                    let pack_id: String = r.get(5)?;
                    let byte_size: i64 = r.get(6)?;
                    let object_count: i64 = r.get(7)?;
                    Ok(Cover {
                        repo_id: RepoId::new(repo_id),
                        ref_name: RefName::new(ref_name).unwrap(),
                        level: level as u8,
                        start_seq: start_seq as VersionSeq,
                        end_seq: end_seq as VersionSeq,
                        pack_id: PackId::from_hex(pack_id).unwrap(),
                        byte_size: byte_size as u64,
                        object_count: object_count as u64,
                    })
                },
            )
            .map_err(sql_err)?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    fn delete_cover(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        level: u8,
        start_seq: VersionSeq,
        end_seq: VersionSeq,
    ) -> Result<bool> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let affected = conn
            .execute(
                "DELETE FROM covers
                 WHERE repo_id = ?1 AND ref_name = ?2 AND level = ?3 AND start_seq = ?4 AND end_seq = ?5",
                params![
                    repo_id.0,
                    ref_name.as_str(),
                    level as i64,
                    start_seq as i64,
                    end_seq as i64
                ],
            )
            .map_err(sql_err)?;
        Ok(affected > 0)
    }
}
