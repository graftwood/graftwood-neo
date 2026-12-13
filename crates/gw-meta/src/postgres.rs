//! PostgreSQL-backed `MetaStore` with row-level per-ref CAS (`SELECT ... FOR UPDATE`)
//! so concurrent pushes to unrelated branches proceed with zero lock contention.

use std::sync::Mutex;

use gw_core::{
    Cover, GwError, MetaStore, Oid, PackId, RefName, RefVersion, RefVersionId, RepoId, Result,
    VersionSeq,
};
use postgres::{Client, NoTls, Row};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SerializedDep {
    ref_name: String,
    seq: VersionSeq,
}

pub struct PostgresMetaStore {
    client: Mutex<Client>,
}

impl PostgresMetaStore {
    /// Connects to PostgreSQL (e.g., `postgres://user:pass@localhost:5432/graftwood`)
    /// and ensures the schema exists.
    pub fn connect(dsn: &str) -> Result<Self> {
        let mut client = Client::connect(dsn, NoTls).map_err(pg_err)?;
        client
            .batch_execute(
                r#"
                CREATE TABLE IF NOT EXISTS ref_heads (
                    repo_id     TEXT NOT NULL,
                    ref_name    TEXT NOT NULL,
                    latest_seq  BIGINT NOT NULL,
                    tip_oid     TEXT NOT NULL,
                    PRIMARY KEY (repo_id, ref_name)
                );

                CREATE TABLE IF NOT EXISTS ref_versions (
                    repo_id     TEXT NOT NULL,
                    ref_name    TEXT NOT NULL,
                    seq         BIGINT NOT NULL,
                    tip_oid     TEXT NOT NULL,
                    prev_oid    TEXT,
                    pack_id     TEXT NOT NULL,
                    causal_deps TEXT NOT NULL,
                    PRIMARY KEY (repo_id, ref_name, seq)
                );

                CREATE INDEX IF NOT EXISTS idx_ref_versions_tip
                    ON ref_versions (repo_id, ref_name, tip_oid);

                CREATE TABLE IF NOT EXISTS covers (
                    repo_id         TEXT NOT NULL,
                    ref_name        TEXT NOT NULL,
                    level           SMALLINT NOT NULL,
                    start_seq       BIGINT NOT NULL,
                    end_seq         BIGINT NOT NULL,
                    pack_id         TEXT NOT NULL,
                    byte_size       BIGINT NOT NULL,
                    object_count    BIGINT NOT NULL,
                    PRIMARY KEY (repo_id, ref_name, level, start_seq, end_seq)
                );

                CREATE INDEX IF NOT EXISTS idx_covers_range
                    ON covers (repo_id, ref_name, start_seq, end_seq);
                "#,
            )
            .map_err(pg_err)?;
        Ok(Self {
            client: Mutex::new(client),
        })
    }
}

fn pg_err(e: postgres::Error) -> GwError {
    GwError::Storage(format!("postgres error: {e}"))
}

fn row_to_ref_version(row: &Row) -> Result<RefVersion> {
    let repo_id: String = row.get(0);
    let ref_name: String = row.get(1);
    let seq: i64 = row.get(2);
    let tip_oid: String = row.get(3);
    let prev_oid: Option<String> = row.get(4);
    let pack_id: String = row.get(5);
    let deps_json: String = row.get(6);

    let raw_deps: Vec<SerializedDep> = serde_json::from_str(&deps_json)
        .map_err(|e| GwError::Storage(format!("json error: {e}")))?;
    let causal_deps = raw_deps
        .into_iter()
        .map(|d| {
            Ok(RefVersionId {
                ref_name: RefName::new(d.ref_name)?,
                seq: d.seq,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(RefVersion {
        repo_id: RepoId::new(repo_id),
        ref_name: RefName::new(ref_name)?,
        seq: seq as VersionSeq,
        tip_oid: Oid::from_hex(tip_oid)?,
        prev_oid: prev_oid.map(Oid::from_hex).transpose()?,
        pack_id: PackId::from_hex(pack_id)?,
        causal_deps,
    })
}

impl MetaStore for PostgresMetaStore {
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
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let mut tx = client.transaction().map_err(pg_err)?;

        for dep in &causal_deps {
            let seq = dep.seq as i64;
            let row = tx
                .query_opt(
                    "SELECT 1 FROM ref_versions WHERE repo_id = $1 AND ref_name = $2 AND seq = $3",
                    &[&repo_id.0, &dep.ref_name.as_str(), &seq],
                )
                .map_err(pg_err)?;
            if row.is_none() {
                return Err(GwError::MissingCausalDep(format!(
                    "{}/{}@{}",
                    repo_id, dep.ref_name, dep.seq
                )));
            }
        }

        // Row-level lock ONLY on this specific `(repo_id, ref_name)` row.
        let current = tx
            .query_opt(
                "SELECT latest_seq, tip_oid FROM ref_heads
                 WHERE repo_id = $1 AND ref_name = $2 FOR UPDATE",
                &[&repo_id.0, &ref_name.as_str()],
            )
            .map_err(pg_err)?;

        let (next_seq, actual_tip) = match current {
            Some(row) => {
                let seq: i64 = row.get(0);
                let tip: String = row.get(1);
                (seq as VersionSeq + 1, Some(Oid::from_hex(tip)?))
            }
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
            .map_err(|e| GwError::Storage(format!("json error: {e}")))?;
        let next_seq_i64 = next_seq as i64;
        let prev_str = expected_prev_oid.map(|o| o.as_str());
        let byte_size_i64 = byte_size as i64;
        let obj_count_i64 = object_count as i64;

        tx.execute(
            "INSERT INTO ref_heads (repo_id, ref_name, latest_seq, tip_oid)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (repo_id, ref_name) DO UPDATE
               SET latest_seq = EXCLUDED.latest_seq, tip_oid = EXCLUDED.tip_oid",
            &[
                &repo_id.0,
                &ref_name.as_str(),
                &next_seq_i64,
                &new_tip_oid.as_str(),
            ],
        )
        .map_err(pg_err)?;

        tx.execute(
            "INSERT INTO ref_versions (repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &repo_id.0,
                &ref_name.as_str(),
                &next_seq_i64,
                &new_tip_oid.as_str(),
                &prev_str,
                &pack_id.as_str(),
                &deps_json,
            ],
        )
        .map_err(pg_err)?;

        let level0: i16 = 0;
        tx.execute(
            "INSERT INTO covers (repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count)
             VALUES ($1, $2, $3, $4, $4, $5, $6, $7)",
            &[
                &repo_id.0,
                &ref_name.as_str(),
                &level0,
                &next_seq_i64,
                &pack_id.as_str(),
                &byte_size_i64,
                &obj_count_i64,
            ],
        )
        .map_err(pg_err)?;

        tx.commit().map_err(pg_err)?;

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
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let row = client
            .query_opt(
                "SELECT v.repo_id, v.ref_name, v.seq, v.tip_oid, v.prev_oid, v.pack_id, v.causal_deps
                 FROM ref_heads h
                 JOIN ref_versions v
                   ON v.repo_id = h.repo_id AND v.ref_name = h.ref_name AND v.seq = h.latest_seq
                 WHERE h.repo_id = $1 AND h.ref_name = $2",
                &[&repo_id.0, &ref_name.as_str()],
            )
            .map_err(pg_err)?;
        row.as_ref().map(row_to_ref_version).transpose()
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
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let seq_i64 = seq as i64;
        let row = client
            .query_opt(
                "SELECT repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps
                 FROM ref_versions
                 WHERE repo_id = $1 AND ref_name = $2 AND seq = $3",
                &[&repo_id.0, &ref_name.as_str(), &seq_i64],
            )
            .map_err(pg_err)?;
        row.as_ref().map(row_to_ref_version).transpose()
    }

    fn find_version_by_tip_oid(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        tip_oid: &Oid,
    ) -> Result<Option<RefVersion>> {
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let row = client
            .query_opt(
                "SELECT repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps
                 FROM ref_versions
                 WHERE repo_id = $1 AND ref_name = $2 AND tip_oid = $3
                 ORDER BY seq DESC LIMIT 1",
                &[&repo_id.0, &ref_name.as_str(), &tip_oid.as_str()],
            )
            .map_err(pg_err)?;
        row.as_ref().map(row_to_ref_version).transpose()
    }

    fn list_refs_with_prefix(&self, repo_id: &RepoId, prefix: &str) -> Result<Vec<RefVersion>> {
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let like = format!("{prefix}%");
        let rows = client
            .query(
                "SELECT v.repo_id, v.ref_name, v.seq, v.tip_oid, v.prev_oid, v.pack_id, v.causal_deps
                 FROM ref_heads h
                 JOIN ref_versions v
                   ON v.repo_id = h.repo_id AND v.ref_name = h.ref_name AND v.seq = h.latest_seq
                 WHERE h.repo_id = $1 AND h.ref_name LIKE $2
                 ORDER BY h.ref_name ASC",
                &[&repo_id.0, &like],
            )
            .map_err(pg_err)?;
        rows.iter().map(row_to_ref_version).collect()
    }

    fn put_cover(&self, cover: Cover) -> Result<()> {
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let level = cover.level as i16;
        let start = cover.start_seq as i64;
        let end = cover.end_seq as i64;
        let byte_size = cover.byte_size as i64;
        let object_count = cover.object_count as i64;
        client
            .execute(
                "INSERT INTO covers (repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT DO NOTHING",
                &[
                    &cover.repo_id.0,
                    &cover.ref_name.as_str(),
                    &level,
                    &start,
                    &end,
                    &cover.pack_id.as_str(),
                    &byte_size,
                    &object_count,
                ],
            )
            .map_err(pg_err)?;
        Ok(())
    }

    fn list_covers_in_range(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        after_seq: VersionSeq,
        up_to_seq: VersionSeq,
    ) -> Result<Vec<Cover>> {
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let after = after_seq as i64;
        let up_to = up_to_seq as i64;
        let rows = client
            .query(
                "SELECT repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count
                 FROM covers
                 WHERE repo_id = $1 AND ref_name = $2 AND end_seq > $3 AND start_seq <= $4
                 ORDER BY start_seq ASC, level DESC",
                &[&repo_id.0, &ref_name.as_str(), &after, &up_to],
            )
            .map_err(pg_err)?;
        rows.iter()
            .map(|r| {
                let repo: String = r.get(0);
                let name: String = r.get(1);
                let level: i16 = r.get(2);
                let start_seq: i64 = r.get(3);
                let end_seq: i64 = r.get(4);
                let pack_id: String = r.get(5);
                let byte_size: i64 = r.get(6);
                let object_count: i64 = r.get(7);
                Ok(Cover {
                    repo_id: RepoId::new(repo),
                    ref_name: RefName::new(name)?,
                    level: level as u8,
                    start_seq: start_seq as VersionSeq,
                    end_seq: end_seq as VersionSeq,
                    pack_id: PackId::from_hex(pack_id)?,
                    byte_size: byte_size as u64,
                    object_count: object_count as u64,
                })
            })
            .collect()
    }

    fn delete_cover(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        level: u8,
        start_seq: VersionSeq,
        end_seq: VersionSeq,
    ) -> Result<bool> {
        let mut client = self
            .client
            .lock()
            .map_err(|e| GwError::Storage(format!("mutex poisoned: {e}")))?;
        let lvl = level as i16;
        let start = start_seq as i64;
        let end = end_seq as i64;
        let affected = client
            .execute(
                "DELETE FROM covers
                 WHERE repo_id = $1 AND ref_name = $2 AND level = $3 AND start_seq = $4 AND end_seq = $5",
                &[&repo_id.0, &ref_name.as_str(), &lvl, &start, &end],
            )
            .map_err(pg_err)?;
        Ok(affected > 0)
    }
}
