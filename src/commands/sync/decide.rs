use anyhow::Result;

use crate::config::schema::ConflictStrategy;

use super::types::{FileInfo, SkipInfo, SyncDecision};

/// Under `conflict_strategy = skip`, the hosts whose copies of a path
/// disagree; `None` when the strategy is not `skip` or all hashes match.
/// Callers must report these as skipped, not as in sync.
pub(crate) fn skip_conflict_hosts(
    file_infos: &[FileInfo],
    strategy: &ConflictStrategy,
) -> Option<(Vec<String>, &'static str)> {
    match strategy {
        ConflictStrategy::Skip => {
            let hashes: std::collections::HashSet<_> = file_infos.iter().map(|f| &f.hash).collect();
            (hashes.len() > 1).then(|| {
                (
                    file_infos.iter().map(|f| f.host.clone()).collect(),
                    "contents differ between hosts (conflict_strategy = skip)",
                )
            })
        }
        ConflictStrategy::Newest => newest_tie_hosts(file_infos).map(|mut hosts| {
            hosts.sort();
            (
                hosts,
                "equal newest mtime but different contents (conflict_strategy = newest)",
            )
        }),
    }
}

/// Hosts sharing the newest mtime when their contents differ (or a hash is
/// unknown): "newest" cannot order them, so the file is a conflict (B33).
fn newest_tie_hosts(file_infos: &[FileInfo]) -> Option<Vec<String>> {
    let max = file_infos.iter().map(|f| f.mtime).max()?;
    let tied: Vec<&FileInfo> = file_infos.iter().filter(|f| f.mtime == max).collect();
    let first = &tied[0].hash;
    let differ = tied.iter().any(|f| f.hash.is_empty() || f.hash != *first);
    (tied.len() > 1 && differ).then(|| tied.iter().map(|f| f.host.clone()).collect())
}

pub(crate) fn make_decisions(
    file_infos: &[FileInfo],
    strategy: &ConflictStrategy,
    path: &str,
    push_missing: bool,
    missing_hosts: &[String],
) -> Vec<SyncDecision> {
    if file_infos.is_empty() {
        return Vec::new();
    }

    let first_hash = &file_infos[0].hash;
    let all_in_sync = !first_hash.is_empty() && file_infos.iter().all(|f| f.hash == *first_hash);

    if all_in_sync && (!push_missing || missing_hosts.is_empty()) {
        return Vec::new();
    }

    match strategy {
        ConflictStrategy::Newest => {
            if newest_tie_hosts(file_infos).is_some() {
                return Vec::new(); // callers report it via `skip_conflict_hosts`
            }
            let source = file_infos.iter().max_by_key(|f| f.mtime).unwrap();

            let mut targets: Vec<String> = file_infos
                .iter()
                .filter(|f| f.host != source.host)
                .filter(|f| f.hash != source.hash)
                .map(|f| f.host.clone())
                .collect();

            if push_missing {
                for h in missing_hosts {
                    if !targets.contains(h) {
                        targets.push(h.clone());
                    }
                }
            }

            if targets.is_empty() {
                return Vec::new();
            }

            let conflict_targets: Vec<_> = file_infos
                .iter()
                .filter(|f| f.host != source.host && f.hash != source.hash)
                .collect();
            let reason = if conflict_targets.is_empty() && push_missing && !missing_hosts.is_empty()
            {
                format!(
                    "in sync on reachable hosts, pushing to {} missing",
                    missing_hosts.len()
                )
            } else {
                let mut r = format!("newest mtime: {}", source.mtime);
                if push_missing && !missing_hosts.is_empty() {
                    r.push_str(&format!(", +{} missing", missing_hosts.len()));
                }
                r
            };

            let synced_hosts: Vec<String> = file_infos
                .iter()
                .filter(|f| f.host != source.host && f.hash == source.hash)
                .map(|f| f.host.clone())
                .collect();

            vec![SyncDecision {
                path: path.to_string(),
                source_host: source.host.clone(),
                target_hosts: targets,
                synced_hosts,
                reason,
                keep_attrs: Vec::new(),
            }]
        }
        ConflictStrategy::Skip => {
            let hashes: std::collections::HashSet<_> = file_infos.iter().map(|f| &f.hash).collect();
            if hashes.len() > 1 {
                tracing::warn!(
                    path = %path,
                    "Conflict detected, skipping (strategy: skip)"
                );
                return Vec::new();
            }

            if push_missing && !missing_hosts.is_empty() && all_in_sync {
                let source = &file_infos[0];
                let synced_hosts: Vec<String> =
                    file_infos.iter().skip(1).map(|f| f.host.clone()).collect();
                return vec![SyncDecision {
                    path: path.to_string(),
                    source_host: source.host.clone(),
                    target_hosts: missing_hosts.to_vec(),
                    synced_hosts,
                    reason: format!("push to {} missing host(s)", missing_hosts.len()),
                    keep_attrs: Vec::new(),
                }];
            }

            Vec::new()
        }
    }
}

pub(crate) fn make_decisions_fixed_source(
    file_infos: &[FileInfo],
    path: &str,
    push_missing: bool,
    missing_hosts: &[String],
    source_name: &str,
) -> Result<(Vec<SyncDecision>, SkipInfo)> {
    let source = match file_infos.iter().find(|f| f.host == source_name) {
        Some(s) => s,
        None => {
            return Ok((
                Vec::new(),
                Some((source_name.to_string(), path.to_string())),
            ));
        }
    };

    let mut targets: Vec<String> = file_infos
        .iter()
        .filter(|f| f.host != source.host)
        .filter(|f| f.hash != source.hash)
        .map(|f| f.host.clone())
        .collect();

    if push_missing {
        for h in missing_hosts {
            if !targets.contains(h) {
                targets.push(h.clone());
            }
        }
    }

    if targets.is_empty() {
        return Ok((Vec::new(), None));
    }

    let synced_hosts: Vec<String> = file_infos
        .iter()
        .filter(|f| f.host != source.host && f.hash == source.hash)
        .map(|f| f.host.clone())
        .collect();

    let mut reason = format!("fixed source: {}", source_name);
    if push_missing && !missing_hosts.is_empty() {
        reason.push_str(&format!(", +{} missing", missing_hosts.len()));
    }

    Ok((
        vec![SyncDecision {
            path: path.to_string(),
            source_host: source.host.clone(),
            target_hosts: targets,
            synced_hosts,
            reason,
            keep_attrs: Vec::new(),
        }],
        None,
    ))
}
