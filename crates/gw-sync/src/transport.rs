//! Inbound (upstream -> Graftwood) and outbound (Graftwood -> upstream) Git sync transport.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gw_core::{
    BlobStore, GwError, MetaStore, Oid, PackId, RefName, RefVersion, RepoId, Result, plan_covers,
};
use gw_derived::DerivedIndex;
use gw_pack::validate_pack;
use metrics::{counter, histogram};
use serde::Serialize;

use crate::config::{SyncMode, SyncRegistry, UpstreamConfig};

#[derive(Debug, Clone, Serialize)]
pub struct SyncResult {
    pub direction: &'static str,
    pub ref_name: String,
    pub tip_oid: String,
    pub status: &'static str,
}

fn temp_staging_dir(label: &str) -> Result<std::path::PathBuf> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("gw-sync-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).map_err(|e| GwError::Storage(e.to_string()))?;
    Ok(dir)
}

fn git_cmd(dir: &Path, auth_token: Option<&str>) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = auth_token {
        cmd.args([
            "-c",
            &format!("http.extraHeader=Authorization: Bearer {token}"),
        ]);
    }
    cmd
}

fn resolve_auth_token(cfg: &UpstreamConfig) -> Option<String> {
    cfg.auth_token_env
        .as_deref()
        .and_then(|var| std::env::var(var).ok())
        .filter(|v| !v.is_empty())
}

/// Pulls `ref_name` from the configured upstream Git repository into `meta`, `blobs`, and `derived`.
pub fn sync_inbound_ref(
    registry: &SyncRegistry,
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    derived: &DerivedIndex,
    repo_id: &RepoId,
    ref_name: &RefName,
) -> Result<SyncResult> {
    let start = Instant::now();
    let cfg = registry
        .get(repo_id)
        .ok_or_else(|| GwError::Storage(format!("no upstream configured for repo {repo_id}")))?;
    if cfg.mode == SyncMode::MirrorOut {
        return Err(GwError::Storage(
            "inbound sync disabled for mirror_out repository".into(),
        ));
    }

    let token = resolve_auth_token(&cfg);
    let stage = temp_staging_dir("in")?;

    let result = (|| -> Result<SyncResult> {
        let init = git_cmd(&stage, None)
            .args(["init", "--bare"])
            .output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !init.status.success() {
            return Err(GwError::Storage(format!(
                "git init --bare failed: {}",
                String::from_utf8_lossy(&init.stderr)
            )));
        }

        // Fetch target ref from upstream into staging bare repo.
        let refspec = format!("{0}:{0}", ref_name.as_str());
        let fetch = git_cmd(&stage, token.as_deref())
            .args(["fetch", "--no-tags", &cfg.upstream_url, &refspec])
            .output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !fetch.status.success() {
            return Err(GwError::Storage(format!(
                "upstream git fetch failed: {}",
                String::from_utf8_lossy(&fetch.stderr)
            )));
        }

        let rev = git_cmd(&stage, None)
            .args(["rev-parse", ref_name.as_str()])
            .output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !rev.status.success() {
            return Err(GwError::Storage(format!(
                "upstream ref not found after fetch: {ref_name}"
            )));
        }
        let tip_oid = Oid::from_hex(String::from_utf8_lossy(&rev.stdout).trim())?;

        // Check if Graftwood already has this exact tip (loop prevention / idempotency).
        let current = meta.get_latest_ref(repo_id, ref_name)?;
        if current.as_ref().map(|rv| &rv.tip_oid) == Some(&tip_oid) {
            registry.record_synced(repo_id, ref_name, tip_oid.clone());
            return Ok(SyncResult {
                direction: "inbound",
                ref_name: ref_name.as_str().to_string(),
                tip_oid: tip_oid.as_str().to_string(),
                status: "already_up_to_date",
            });
        }

        // Pack all objects reachable from `tip_oid` into a valid self-contained Git v2 L0 packfile.
        let mut pack_child = git_cmd(&stage, None)
            .args(["pack-objects", "--stdout", "--revs", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if let Some(mut stdin) = pack_child.stdin.take() {
            writeln!(stdin, "{tip_oid}").map_err(|e| GwError::Storage(e.to_string()))?;
        }
        let pack_out = pack_child
            .wait_with_output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !pack_out.status.success() {
            return Err(GwError::Storage(format!(
                "git pack-objects failed: {}",
                String::from_utf8_lossy(&pack_out.stderr)
            )));
        }

        let pack_bytes = pack_out.stdout;
        let validated = validate_pack(&pack_bytes)?;
        blobs.put_pack(&validated.pack_id, &pack_bytes)?;
        let _ = derived.index_pack_bytes(&pack_bytes)?;

        let expected_prev = current.as_ref().map(|rv| &rv.tip_oid);
        let _rv: RefVersion = meta.append_ref_version(
            repo_id,
            ref_name,
            expected_prev,
            tip_oid.clone(),
            validated.pack_id,
            validated.byte_size,
            validated.object_count,
            Vec::new(),
        )?;

        registry.record_synced(repo_id, ref_name, tip_oid.clone());
        counter!("gw_sync_inbound_total").increment(1);
        histogram!("gw_sync_duration_ms", "direction" => "inbound")
            .record(start.elapsed().as_secs_f64() * 1000.0);

        Ok(SyncResult {
            direction: "inbound",
            ref_name: ref_name.as_str().to_string(),
            tip_oid: tip_oid.as_str().to_string(),
            status: "synced",
        })
    })();

    let _ = std::fs::remove_dir_all(&stage);
    result
}

/// Pushes `source_ref` from Graftwood Neo to `target_ref` on the configured upstream Git repository.
pub fn sync_outbound_ref(
    registry: &SyncRegistry,
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    repo_id: &RepoId,
    source_ref: &RefName,
    target_ref: &RefName,
) -> Result<SyncResult> {
    let start = Instant::now();
    let cfg = registry
        .get(repo_id)
        .ok_or_else(|| GwError::Storage(format!("no upstream configured for repo {repo_id}")))?;
    if cfg.mode == SyncMode::MirrorIn {
        return Err(GwError::Storage(
            "outbound sync disabled for mirror_in repository".into(),
        ));
    }
    if !cfg.outbound_prefixes.is_empty()
        && !cfg
            .outbound_prefixes
            .iter()
            .any(|p| target_ref.as_str().starts_with(p))
    {
        return Err(GwError::Storage(format!(
            "target ref {target_ref} is not allowed by outbound_prefixes"
        )));
    }

    let latest = meta
        .get_latest_ref(repo_id, source_ref)?
        .ok_or_else(|| GwError::RefNotFound {
            repo_id: repo_id.clone(),
            ref_name: source_ref.clone(),
        })?;

    // Collect all packfiles needed for `source_ref` and its causal dependencies.
    let mut packs_to_unpack: Vec<PackId> = Vec::new();
    let mut seen_packs: HashSet<PackId> = HashSet::new();

    // Include trunk / causal dep covers first so thin packs unpack cleanly.
    let mut dep_refs: Vec<(RefName, u64)> = Vec::new();
    for seq in 1..=latest.seq {
        if let Some(v) = meta.get_ref_version(repo_id, source_ref, seq)? {
            for dep in v.causal_deps {
                dep_refs.push((dep.ref_name, dep.seq));
            }
        }
    }
    dep_refs.push((source_ref.clone(), latest.seq));

    for (r_name, up_to) in dep_refs {
        let covers = meta.list_covers_in_range(repo_id, &r_name, 0, up_to)?;
        let plan = plan_covers(0, up_to, &covers)?;
        for pid in plan.packs {
            if seen_packs.insert(pid.clone()) {
                packs_to_unpack.push(pid);
            }
        }
    }

    let token = resolve_auth_token(&cfg);
    let stage = temp_staging_dir("out")?;

    let result = (|| -> Result<SyncResult> {
        let init = git_cmd(&stage, None)
            .args(["init", "--bare"])
            .output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !init.status.success() {
            return Err(GwError::Storage("git init --bare failed".into()));
        }

        // Unpack all planned immutable packs into the staging bare repo.
        for pid in &packs_to_unpack {
            let bytes = blobs.get_pack(pid)?;
            let mut unpack = git_cmd(&stage, None)
                .args(["unpack-objects", "-q"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| GwError::Storage(e.to_string()))?;
            if let Some(mut stdin) = unpack.stdin.take() {
                stdin
                    .write_all(&bytes)
                    .map_err(|e| GwError::Storage(e.to_string()))?;
            }
            let out = unpack
                .wait_with_output()
                .map_err(|e| GwError::Storage(e.to_string()))?;
            if !out.status.success() {
                return Err(GwError::Storage(format!(
                    "git unpack-objects failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                )));
            }
        }

        // Point local staging ref at `latest.tip_oid` and push to upstream.
        let upd = git_cmd(&stage, None)
            .args(["update-ref", source_ref.as_str(), latest.tip_oid.as_str()])
            .output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !upd.status.success() {
            return Err(GwError::Storage(format!(
                "git update-ref failed: {}",
                String::from_utf8_lossy(&upd.stderr)
            )));
        }

        let refspec = format!("{}:{}", source_ref.as_str(), target_ref.as_str());
        let push = git_cmd(&stage, token.as_deref())
            .args(["push", &cfg.upstream_url, &refspec])
            .output()
            .map_err(|e| GwError::Storage(e.to_string()))?;
        if !push.status.success() {
            return Err(GwError::Storage(format!(
                "upstream git push failed: {}",
                String::from_utf8_lossy(&push.stderr)
            )));
        }

        registry.record_synced(repo_id, target_ref, latest.tip_oid.clone());
        counter!("gw_sync_outbound_total").increment(1);
        histogram!("gw_sync_duration_ms", "direction" => "outbound")
            .record(start.elapsed().as_secs_f64() * 1000.0);

        Ok(SyncResult {
            direction: "outbound",
            ref_name: target_ref.as_str().to_string(),
            tip_oid: latest.tip_oid.as_str().to_string(),
            status: "pushed",
        })
    })();

    let _ = std::fs::remove_dir_all(&stage);
    result
}
