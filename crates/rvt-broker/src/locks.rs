use chrono::{DateTime, Duration, Utc};
use rvt_ledger::LedgerStore;
use rvt_protocol::{
    CentralClaimSummary, CentralIdentity, ErrorCode, LeaseHolderInfo, LeaseInfo, LeaseMode,
    RvtError, SessionInfo,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct Waiter {
    waiter_id: String,
    mode: LeaseMode,
}

struct LockState {
    sessions: HashMap<String, SessionInfo>,
    doc_leases: HashMap<String, Vec<LeaseInfo>>,
    wait_queues: HashMap<String, VecDeque<Waiter>>,
    central_claims: BTreeMap<String, CentralClaimSummary>,
}

pub struct LockManager {
    ledger: Arc<LedgerStore>,
    state: Mutex<LockState>,
    notify: Notify,
}

impl LockManager {
    pub fn new(ledger: Arc<LedgerStore>) -> Self {
        let mut sessions = HashMap::new();
        if let Ok(loaded) = ledger.load_active_sessions() {
            for s in loaded {
                sessions.insert(s.session_id.clone(), s);
            }
        }

        let mut doc_leases: HashMap<String, Vec<LeaseInfo>> = HashMap::new();
        if let Ok(loaded) = ledger.load_active_leases() {
            let now = Utc::now();
            for l in loaded {
                if l.expires_at > now {
                    doc_leases.entry(l.doc_key.clone()).or_default().push(l);
                } else {
                    let _ = ledger.mark_lease_released(&l.lease_id);
                }
            }
        }

        Self {
            ledger,
            state: Mutex::new(LockState {
                sessions,
                doc_leases,
                wait_queues: HashMap::new(),
                central_claims: BTreeMap::new(),
            }),
            notify: Notify::new(),
        }
    }

    pub fn start_session(
        &self,
        name: String,
        agent_label: String,
        parent_pid: Option<u32>,
        process_chain: Vec<String>,
        ttl_secs: u64,
    ) -> SessionInfo {
        let now = Utc::now();
        let ttl = ttl_secs.max(30);
        let info = SessionInfo {
            session_id: format!("s_{}", &Uuid::new_v4().simple().to_string()[..10]),
            name,
            agent_label,
            parent_pid,
            process_chain,
            ttl_secs: ttl,
            created_at: now,
            last_seen: now,
            expires_at: now + Duration::seconds(ttl as i64),
            active: true,
        };
        let _ = self.ledger.upsert_session(&info);
        self.state
            .lock()
            .unwrap()
            .sessions
            .insert(info.session_id.clone(), info.clone());
        info
    }

    pub fn touch_session(&self, session_id: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(s) = st.sessions.get_mut(session_id) {
            let now = Utc::now();
            s.last_seen = now;
            s.expires_at = now + Duration::seconds(s.ttl_secs as i64);
            let _ = self.ledger.upsert_session(s);
        }
    }

    pub fn end_session(&self, session_id: &str) -> Option<SessionInfo> {
        let mut st = self.state.lock().unwrap();
        let mut ended = st.sessions.remove(session_id)?;
        ended.active = false;
        let _ = self.ledger.upsert_session(&ended);
        self.release_all_session_leases_locked(&mut st, session_id);
        drop(st);
        self.notify.notify_waiters();
        Some(ended)
    }

    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        self.state.lock().unwrap().sessions.values().cloned().collect()
    }

    pub fn get_session(&self, session_id: &str) -> Option<SessionInfo> {
        self.state.lock().unwrap().sessions.get(session_id).cloned()
    }

    pub async fn acquire_lease(
        &self,
        doc_key: &str,
        instance_pid: Option<u32>,
        session_id: &str,
        agent_label: &str,
        mode: LeaseMode,
        explicit: bool,
        ttl_secs: u64,
        wait_secs: u64,
    ) -> Result<(LeaseInfo, bool, u64), RvtError> {
        let norm_doc = doc_key.to_ascii_lowercase();
        let waiter_id = Uuid::new_v4().simple().to_string();
        let start = std::time::Instant::now();
        let deadline = start + std::time::Duration::from_secs(wait_secs);

        {
            let mut st = self.state.lock().unwrap();
            self.purge_expired_locked(&mut st);

            if !explicit {
                if let Some(existing) = self.find_compatible_session_lease(&st, &norm_doc, session_id, mode) {
                    return Ok((existing, true, 0));
                }
            }

            st.wait_queues
                .entry(norm_doc.clone())
                .or_default()
                .push_back(Waiter {
                    waiter_id: waiter_id.clone(),
                    mode,
                });
        }

        loop {
            let notified = self.notify.notified();
            {
                let mut st = self.state.lock().unwrap();
                self.purge_expired_locked(&mut st);

                if self.can_grant_head(&st, &norm_doc, &waiter_id, session_id, mode) {
                    if let Some(q) = st.wait_queues.get_mut(&norm_doc) {
                        if let Some(pos) = q.iter().position(|w| w.waiter_id == waiter_id) {
                            q.remove(pos);
                        }
                    }

                    let now = Utc::now();
                    let ttl = ttl_secs.max(15);
                    let lease = LeaseInfo {
                        lease_id: format!("l_{}", &Uuid::new_v4().simple().to_string()[..8]),
                        doc_key: norm_doc.clone(),
                        instance_pid,
                        session_id: session_id.to_string(),
                        agent_label: agent_label.to_string(),
                        mode,
                        explicit,
                        ttl_secs: ttl,
                        acquired_at: now,
                        expires_at: now + Duration::seconds(ttl as i64),
                    };
                    if explicit {
                        let _ = self.ledger.upsert_lease(&lease);
                    }
                    st.doc_leases
                        .entry(norm_doc.clone())
                        .or_default()
                        .push(lease.clone());

                    let waited_ms = start.elapsed().as_millis() as u64;
                    drop(st);
                    self.notify.notify_waiters();
                    return Ok((lease, false, waited_ms));
                }

                if std::time::Instant::now() >= deadline {
                    if let Some(q) = st.wait_queues.get_mut(&norm_doc) {
                        if let Some(pos) = q.iter().position(|w| w.waiter_id == waiter_id) {
                            q.remove(pos);
                        }
                    }
                    let holder = st
                        .doc_leases
                        .get(&norm_doc)
                        .and_then(|v| v.first())
                        .map(|h| LeaseHolderInfo {
                            lease_id: h.lease_id.clone(),
                            session_id: h.session_id.clone(),
                            agent_label: h.agent_label.clone(),
                            mode: h.mode,
                            acquired_at: h.acquired_at,
                            expires_at: h.expires_at,
                        });
                    let code = if wait_secs == 0 {
                        ErrorCode::DocLocked
                    } else {
                        ErrorCode::LeaseTimeout
                    };
                    let msg = match &holder {
                        Some(h) => format!(
                            "Document '{doc_key}' is locked ({:?}) by session '{}' ({}) until {}",
                            h.mode, h.session_id, h.agent_label, h.expires_at
                        ),
                        None => format!("Timed out waiting for lease on '{doc_key}'"),
                    };
                    let mut err = RvtError::new(code, msg);
                    err.holder = holder;
                    return Err(err);
                }
            }

            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let sleep_dur = remaining.min(std::time::Duration::from_millis(250));
            let _ = tokio::time::timeout(sleep_dur, notified).await;
        }
    }

    pub fn renew_lease(&self, lease_id: &str, ttl_secs: u64) -> Option<LeaseInfo> {
        let mut st = self.state.lock().unwrap();
        let now = Utc::now();
        for leases in st.doc_leases.values_mut() {
            for l in leases.iter_mut() {
                if l.lease_id == lease_id {
                    l.ttl_secs = ttl_secs.max(15);
                    l.expires_at = now + Duration::seconds(l.ttl_secs as i64);
                    if l.explicit {
                        let _ = self.ledger.upsert_lease(l);
                    }
                    return Some(l.clone());
                }
            }
        }
        None
    }

    pub fn release_lease(&self, lease_id: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let mut found = false;
        for leases in st.doc_leases.values_mut() {
            let before = leases.len();
            leases.retain(|l| l.lease_id != lease_id);
            if leases.len() != before {
                found = true;
            }
        }
        st.doc_leases.retain(|_, v| !v.is_empty());
        if found {
            let _ = self.ledger.mark_lease_released(lease_id);
        }
        drop(st);
        if found {
            self.notify.notify_waiters();
        }
        found
    }

    pub fn list_leases(&self) -> Vec<LeaseInfo> {
        let mut st = self.state.lock().unwrap();
        self.purge_expired_locked(&mut st);
        st.doc_leases
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect()
    }

    pub fn reap_dead_and_expired<F>(&self, is_pid_alive: F) -> Vec<String>
    where
        F: Fn(u32) -> bool,
    {
        let mut st = self.state.lock().unwrap();
        let now = Utc::now();
        let mut dead_sessions = Vec::new();

        for (sid, s) in &st.sessions {
            let expired = s.expires_at <= now;
            let parent_dead = s.parent_pid.map(|pid| !is_pid_alive(pid)).unwrap_or(false);
            if expired || parent_dead {
                dead_sessions.push(sid.clone());
            }
        }

        for sid in &dead_sessions {
            if let Some(mut s) = st.sessions.remove(sid) {
                s.active = false;
                let _ = self.ledger.upsert_session(&s);
            }
            self.release_all_session_leases_locked(&mut st, sid);
        }

        let had_expired_leases = self.purge_expired_locked(&mut st);
        drop(st);
        if !dead_sessions.is_empty() || had_expired_leases {
            self.notify.notify_waiters();
        }
        dead_sessions
    }

    pub fn check_central_claim(
        &self,
        central: &CentralIdentity,
        requesting_pid: Option<u32>,
    ) -> Result<(), CentralClaimSummary> {
        let key = central.key();
        let st = self.state.lock().unwrap();
        if let Some(claim) = st.central_claims.get(&key) {
            if Some(claim.instance_pid) != requesting_pid {
                return Err(claim.clone());
            }
        }
        Ok(())
    }

    pub fn claim_central(
        &self,
        central: &CentralIdentity,
        instance_pid: u32,
        revit_year: u16,
        session_name: Option<String>,
        doc_id: String,
    ) -> Result<(), CentralClaimSummary> {
        let key = central.key();
        let mut st = self.state.lock().unwrap();
        if let Some(existing) = st.central_claims.get(&key) {
            if existing.instance_pid != instance_pid {
                return Err(existing.clone());
            }
        }
        st.central_claims.insert(
            key.clone(),
            CentralClaimSummary {
                central_key: key,
                instance_pid,
                revit_year,
                session_name,
                doc_id,
            },
        );
        Ok(())
    }

    pub fn release_central_claims_for_pid(&self, pid: u32) {
        let mut st = self.state.lock().unwrap();
        st.central_claims.retain(|_, c| c.instance_pid != pid);
    }

    pub fn release_central_claim_for_doc(&self, pid: u32, doc_id: &str) {
        let mut st = self.state.lock().unwrap();
        st.central_claims
            .retain(|_, c| !(c.instance_pid == pid && c.doc_id == doc_id));
    }

    pub fn list_central_claims(&self) -> BTreeMap<String, CentralClaimSummary> {
        self.state.lock().unwrap().central_claims.clone()
    }

    fn find_compatible_session_lease(
        &self,
        st: &LockState,
        doc_key: &str,
        session_id: &str,
        requested: LeaseMode,
    ) -> Option<LeaseInfo> {
        let leases = st.doc_leases.get(doc_key)?;
        for l in leases {
            if l.session_id != session_id {
                continue;
            }
            let covers = match (l.mode, requested) {
                (LeaseMode::Lifecycle, _) => true,
                (LeaseMode::Write, LeaseMode::Write | LeaseMode::Read) => true,
                (LeaseMode::Read, LeaseMode::Read) => true,
                _ => false,
            };
            if covers {
                return Some(l.clone());
            }
        }
        None
    }

    fn can_grant_head(
        &self,
        st: &LockState,
        doc_key: &str,
        waiter_id: &str,
        session_id: &str,
        mode: LeaseMode,
    ) -> bool {
        if let Some(q) = st.wait_queues.get(doc_key) {
            for w in q {
                if w.waiter_id == waiter_id {
                    break;
                }
                if !(mode == LeaseMode::Read && w.mode == LeaseMode::Read) {
                    return false;
                }
            }
        }

        let Some(active) = st.doc_leases.get(doc_key) else {
            return true;
        };
        if active.is_empty() {
            return true;
        }

        match mode {
            LeaseMode::Read => active
                .iter()
                .all(|l| l.mode == LeaseMode::Read || l.session_id == session_id),
            LeaseMode::Write | LeaseMode::Lifecycle => {
                active.iter().all(|l| l.session_id == session_id)
            }
        }
    }

    fn release_all_session_leases_locked(&self, st: &mut LockState, session_id: &str) {
        for leases in st.doc_leases.values_mut() {
            for l in leases.iter().filter(|l| l.session_id == session_id) {
                if l.explicit {
                    let _ = self.ledger.mark_lease_released(&l.lease_id);
                }
            }
            leases.retain(|l| l.session_id != session_id);
        }
        st.doc_leases.retain(|_, v| !v.is_empty());
    }

    fn purge_expired_locked(&self, st: &mut LockState) -> bool {
        let now: DateTime<Utc> = Utc::now();
        let mut changed = false;
        for leases in st.doc_leases.values_mut() {
            let before = leases.len();
            for l in leases.iter().filter(|l| l.expires_at <= now) {
                if l.explicit {
                    let _ = self.ledger.mark_lease_released(&l.lease_id);
                }
            }
            leases.retain(|l| l.expires_at > now);
            if leases.len() != before {
                changed = true;
            }
        }
        st.doc_leases.retain(|_, v| !v.is_empty());
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fifo_leases_shared_readers_and_exclusive_writers() {
        let ledger = Arc::new(LedgerStore::open_in_memory().unwrap());
        let lm = Arc::new(LockManager::new(ledger));

        let (r1, _, _) = lm
            .acquire_lease("docA", Some(100), "s1", "a1", LeaseMode::Read, true, 60, 1)
            .await
            .unwrap();
        let (r2, _, _) = lm
            .acquire_lease("docA", Some(100), "s2", "a2", LeaseMode::Read, true, 60, 1)
            .await
            .unwrap();

        let err = lm
            .acquire_lease("docA", Some(100), "s3", "a3", LeaseMode::Write, true, 60, 0)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::DocLocked);
        assert!(err.holder.is_some());

        let lm2 = lm.clone();
        let writer_task = tokio::spawn(async move {
            lm2.acquire_lease("docA", Some(100), "s3", "a3", LeaseMode::Write, true, 60, 5)
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(lm.release_lease(&r1.lease_id));
        assert!(lm.release_lease(&r2.lease_id));

        let (w1, _, waited_ms) = writer_task.await.unwrap().unwrap();
        assert_eq!(w1.mode, LeaseMode::Write);
        assert!(waited_ms >= 40);

        let (re, reentrant, _) = lm
            .acquire_lease("docA", Some(100), "s3", "a3", LeaseMode::Write, false, 60, 0)
            .await
            .unwrap();
        assert!(reentrant);
        assert_eq!(re.lease_id, w1.lease_id);
    }

    #[test]
    fn central_claim_blocks_second_instance() {
        let ledger = Arc::new(LedgerStore::open_in_memory().unwrap());
        let lm = LockManager::new(ledger);
        let central = CentralIdentity::File {
            unc_path: r"\\srv\share\Tower.rvt".into(),
        };
        lm.claim_central(&central, 15832, 2024, Some("wall-cleanup".into()), "d_1".into())
            .unwrap();

        assert!(lm.check_central_claim(&central, Some(15832)).is_ok());

        let conflict = lm.check_central_claim(&central, Some(99999)).unwrap_err();
        assert_eq!(conflict.instance_pid, 15832);
        assert_eq!(conflict.revit_year, 2024);
        assert_eq!(conflict.session_name.as_deref(), Some("wall-cleanup"));
    }
}
