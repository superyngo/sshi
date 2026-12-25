use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::host::sftp::UploadAttrs;
use anyhow::{Context as _, Result};

use crate::config::schema::HostEntry;
use crate::host::concurrency::ConcurrencyLimiter;
use crate::host::session_pool::SessionPool;

use super::types::SyncDecision;

pub(crate) async fn distribute_pooled(
    hosts: &[Arc<HostEntry>],
    decision: &SyncDecision,
    timeout: u64,
    limiter: &ConcurrencyLimiter,
    sessions: &Arc<dyn SessionPool>,
    mode: Option<u32>,
) -> Result<(Vec<String>, Vec<(String, String)>)> {
    let source = hosts
        .iter()
        .find(|h| h.name == decision.source_host)
        .ok_or_else(|| anyhow::anyhow!("Source host not found: {}", decision.source_host))?;

    let temp_dir = tempfile::tempdir()?;
    let local_temp = temp_dir.path().join("sshi_relay");
    let source_attrs = {
        let _permit = limiter.acquire(&source.name).await;
        sessions
            .download(source, &decision.path, &local_temp, timeout)
            .await?
    };
    // B86: copies keep the source's time, or `newest` would later prefer a
    // stale copy to a newer edit.
    let attrs = UploadAttrs {
        mtime: source_attrs.mtime,
        source_mode: source_attrs.mode,
        mode,
    };

    let mut set = tokio::task::JoinSet::new();

    for target_name in &decision.target_hosts {
        let target = hosts
            .iter()
            .find(|h| h.name == *target_name)
            .ok_or_else(|| anyhow::anyhow!("Target host not found: {}", target_name))?;

        let target = Arc::clone(target);
        let local_temp = local_temp.clone();
        let remote_path = decision.path.clone();
        let target_name = target_name.clone();
        let sessions = Arc::clone(sessions);

        let limiter = limiter.clone();

        set.spawn(async move {
            let _permit = limiter.acquire(&target_name).await;

            let result = sessions
                .upload(&target, &local_temp, &remote_path, attrs, timeout)
                .await;
            (target_name, result)
        });
    }

    let mut succeeded = Vec::new();
    let mut failed = Vec::new();
    while let Some(joined) = set.join_next().await {
        let (target_name, result) = joined.context("task panic")?;
        match result {
            Ok(()) => {
                succeeded.push(target_name.clone());
            }
            Err(e) => failed.push((target_name, format!("{e:#}"))),
        }
    }

    Ok((succeeded, failed))
}

/// Which hosts got a file and which failed, or why its source gave none.
pub(crate) type Distributed = Result<(Vec<String>, Vec<(String, String)>)>;

/// [`distribute_pooled`] for many decisions, up to `window` paths at a time
/// (B111). Decisions on one path run one after another; results come back in
/// the order of the decisions. Dropping this stops the transfers.
pub(crate) struct Distribution {
    pending: VecDeque<Vec<(usize, SyncDecision, Option<u32>)>>,
    running: tokio::task::JoinSet<Vec<(usize, Distributed)>>,
    done: HashMap<usize, Distributed>,
    next: usize,
    window: usize,
    hosts: Vec<Arc<HostEntry>>,
    timeout: u64,
    limiter: ConcurrencyLimiter,
    sessions: Arc<dyn SessionPool>,
}

impl Distribution {
    pub(crate) fn new(
        hosts: &[Arc<HostEntry>],
        decisions: &[SyncDecision],
        mode_of: impl Fn(&str) -> Option<u32>,
        timeout: u64,
        window: usize,
        limiter: &ConcurrencyLimiter,
        sessions: &Arc<dyn SessionPool>,
    ) -> Self {
        let mut groups: Vec<Vec<(usize, SyncDecision, Option<u32>)>> = Vec::new();
        let mut group_of: HashMap<&str, usize> = HashMap::new();
        for (i, d) in decisions.iter().enumerate() {
            let g = *group_of.entry(&d.path).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[g].push((i, d.clone(), mode_of(&d.path)));
        }
        Self {
            pending: groups.into(),
            running: tokio::task::JoinSet::new(),
            done: HashMap::new(),
            next: 0,
            window: window.max(1),
            hosts: hosts.to_vec(),
            timeout,
            limiter: limiter.clone(),
            sessions: Arc::clone(sessions),
        }
    }

    fn start_pending(&mut self) {
        while self.running.len() < self.window {
            let Some(group) = self.pending.pop_front() else {
                break;
            };
            let hosts = self.hosts.clone();
            let timeout = self.timeout;
            let limiter = self.limiter.clone();
            let sessions = Arc::clone(&self.sessions);
            self.running.spawn(async move {
                let mut results = Vec::new();
                for (i, decision, mode) in group {
                    let result =
                        distribute_pooled(&hosts, &decision, timeout, &limiter, &sessions, mode)
                            .await;
                    results.push((i, result));
                }
                results
            });
        }
    }

    /// The result for the next decision, or `None` after the last one.
    pub(crate) async fn next(&mut self) -> Result<Option<Distributed>> {
        loop {
            if let Some(result) = self.done.remove(&self.next) {
                self.next += 1;
                return Ok(Some(result));
            }
            self.start_pending();
            let Some(joined) = self.running.join_next().await else {
                return Ok(None);
            };
            self.done.extend(joined.context("task panic")?);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::session_pool_mock::MockSessionPool;
    use crate::host::sftp::SourceAttrs;

    fn make_host(name: &str) -> Arc<HostEntry> {
        Arc::new(HostEntry::placeholder(name, name))
    }

    /// B86, B87: every copy gets the source's time and mode, and the entry's.
    #[tokio::test]
    async fn uploads_carry_the_source_and_entry_attributes() {
        let hosts = vec![make_host("src"), make_host("h1")];
        let names = vec!["src".to_string(), "h1".to_string()];
        let limiter = ConcurrencyLimiter::new(2, 1, &names);
        let mock = Arc::new(MockSessionPool::new(names).with_source_attrs(SourceAttrs {
            mtime: Some(1000),
            mode: Some(0o755),
        }));
        let pool = Arc::clone(&mock) as Arc<dyn SessionPool>;
        let decision = SyncDecision {
            path: "/tmp/foo".to_string(),
            source_host: "src".to_string(),
            target_hosts: vec!["h1".to_string()],
            synced_hosts: vec![],
            reason: "test".to_string(),
        };

        distribute_pooled(&hosts, &decision, 5, &limiter, &pool, Some(0o600))
            .await
            .unwrap();
        assert_eq!(
            mock.upload_attrs(),
            vec![UploadAttrs {
                mtime: Some(1000),
                source_mode: Some(0o755),
                mode: Some(0o600),
            }]
        );
    }

    #[tokio::test]
    async fn test_distribute_pooled_acquires_per_host_first() {
        let hosts = vec![make_host("src"), make_host("h1"), make_host("h2")];
        let host_names = vec!["src".to_string(), "h1".to_string(), "h2".to_string()];
        // Global limit = 1, per-host = 1.
        let limiter = ConcurrencyLimiter::new(1, 1, &host_names);

        // Pre-acquire h1 permit to simulate a saturated host.
        let h1_sem = limiter.per_host_semaphore("h1").unwrap();
        let _h1_hold = h1_sem.acquire_owned().await.unwrap();

        let pool = Arc::new(MockSessionPool::new(host_names.clone())) as Arc<dyn SessionPool>;

        // Target h2 has its per-host permit free.
        let decision = SyncDecision {
            path: "/tmp/foo".to_string(),
            source_host: "src".to_string(),
            target_hosts: vec!["h2".to_string()],
            synced_hosts: vec![],
            reason: "test".to_string(),
        };

        let result = distribute_pooled(&hosts, &decision, 5, &limiter, &pool, None).await;
        assert!(result.is_ok());
        let (succeeded, failed) = result.unwrap();
        assert_eq!(succeeded, vec!["h2".to_string()]);
        assert!(failed.is_empty());
    }

    #[tokio::test]
    async fn test_distribute_pooled_multiple_targets() {
        let hosts = vec![make_host("src"), make_host("h1"), make_host("h2")];
        let host_names = vec!["src".to_string(), "h1".to_string(), "h2".to_string()];
        let limiter = ConcurrencyLimiter::new(2, 2, &host_names);
        let pool = Arc::new(MockSessionPool::new(host_names.clone())) as Arc<dyn SessionPool>;

        let decision = SyncDecision {
            path: "/tmp/bar".to_string(),
            source_host: "src".to_string(),
            target_hosts: vec!["h1".to_string(), "h2".to_string()],
            synced_hosts: vec![],
            reason: "test".to_string(),
        };

        let result = distribute_pooled(&hosts, &decision, 5, &limiter, &pool, None).await;
        assert!(result.is_ok());
        let (mut succeeded, failed) = result.unwrap();
        succeeded.sort();
        assert_eq!(succeeded, vec!["h1".to_string(), "h2".to_string()]);
        assert!(failed.is_empty());
    }

    /// Runs the decisions, returning each one's failed hosts in turn.
    async fn run_all(mock: &Arc<MockSessionPool>, paths: &[&str], window: usize) -> Vec<usize> {
        let hosts = vec![make_host("src"), make_host("h1")];
        let names = vec!["src".to_string(), "h1".to_string()];
        let limiter = ConcurrencyLimiter::new(8, 8, &names);
        let sessions = Arc::clone(mock) as Arc<dyn SessionPool>;
        let decisions: Vec<SyncDecision> = paths
            .iter()
            .map(|path| SyncDecision {
                path: path.to_string(),
                source_host: "src".to_string(),
                target_hosts: vec!["h1".to_string()],
                synced_hosts: vec![],
                reason: "test".to_string(),
            })
            .collect();
        let mut distribution =
            Distribution::new(&hosts, &decisions, |_| None, 5, window, &limiter, &sessions);
        let mut failures = Vec::new();
        while let Some(result) = distribution.next().await.unwrap() {
            failures.push(result.unwrap().1.len());
        }
        failures
    }

    fn slow_mock() -> Arc<MockSessionPool> {
        Arc::new(
            MockSessionPool::new(vec!["src".into(), "h1".into()])
                .with_upload_delay("/a", 60)
                .with_upload_delay("/b", 20)
                .with_upload_delay("/c", 20)
                .with_upload_error("h1", "/b", "refused"),
        )
    }

    /// B111: files overlap up to the window, and results keep their order
    /// although the first file is the slowest.
    #[tokio::test]
    async fn files_are_copied_together_and_reported_in_order() {
        for (window, peak) in [(1, 1), (2, 2), (8, 3)] {
            let mock = slow_mock();
            assert_eq!(run_all(&mock, &["/a", "/b", "/c"], window).await, [0, 1, 0]);
            assert_eq!(mock.peak_uploading(), peak, "window {window}");
        }
    }

    /// B111: two decisions on one path never write it at the same time.
    #[tokio::test]
    async fn one_path_is_never_copied_twice_at_once() {
        let mock = slow_mock();
        assert_eq!(run_all(&mock, &["/a", "/a"], 8).await, [0, 0]);
        assert_eq!(mock.peak_uploading(), 1);
    }
}
