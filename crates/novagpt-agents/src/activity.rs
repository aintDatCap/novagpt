//! Authenticated activity and bounded subscriptions.
use super::{
    ActivityEvent, AgentActivity, AgentActivityWait, AgentError, AgentManager, AgentResult,
    AgentState, AgentWait, MAX_ACTIVITY_REPORTS, MAX_WAIT_SECONDS,
};
use tokio::{
    sync::watch,
    time::{Duration, timeout},
};

impl AgentManager {
    /// Report one safe, authenticated event for a ready, nonterminal execution.
    /// The worker cannot supply arbitrary descriptions or other metadata.
    pub async fn progress(&self, id: &str, code: &str, kind: &str) -> AgentResult<ActivityEvent> {
        let mut agents = self.inner.entries.lock().await;
        let entry = agents.get_mut(id).ok_or(AgentError::ActivityDenied)?;
        if !entry.ready
            || !matches!(entry.info.state, AgentState::Running | AgentState::Waiting)
            || entry.completion_claimed
            || entry.activity_reports >= MAX_ACTIVITY_REPORTS
            || !entry.accept_code(code)
        {
            return Err(AgentError::ActivityDenied);
        }
        let description = match kind {
            "working" => "Working on the assigned task",
            "reading" => "Reviewing relevant source material",
            "editing" => "Preparing changes",
            "testing" => "Checking behavior",
            "reviewing" => "Reviewing findings",
            "blocked" => "Worker reported a blocker",
            _ => return Err(AgentError::Invalid),
        };
        entry.activity_reports += 1;
        entry.record_activity(kind, description)
    }

    /// Read-only activity snapshot. No credential is disclosed.
    pub async fn activity(&self, id: &str) -> AgentResult<AgentActivity> {
        self.activity_since(id, 0).await
    }

    pub async fn activity_since(
        &self,
        id: &str,
        after_sequence: u64,
    ) -> AgentResult<AgentActivity> {
        let entries = self.inner.entries.lock().await;
        if let Some(entry) = entries.get(id) {
            return Ok(entry.activity_since(after_sequence));
        }
        let info = self
            .recovered()
            .iter()
            .find(|info| info.id == id)
            .ok_or(AgentError::NotFound)?;
        Ok(AgentActivity {
            id: info.id.clone(),
            epoch: info.epoch,
            state: info.state,
            cursor: 0,
            dropped_before: 0,
            events: Vec::new(),
        })
    }

    /// Cursor-based bounded wait for new progress, epoch change or terminal state.
    /// This does not alter the existing subagent_wait lifecycle contract.
    pub async fn wait_activity(
        &self,
        id: &str,
        after_sequence: u64,
        known_epoch: Option<u64>,
        max_wait_seconds: u64,
    ) -> AgentResult<AgentActivityWait> {
        if !(1..=MAX_WAIT_SECONDS).contains(&max_wait_seconds) {
            return Err(AgentError::Invalid);
        }
        let Some(mut updates) = self.subscribe(id).await? else {
            return Ok(AgentActivityWait {
                activity: self.activity_since(id, after_sequence).await?,
                timed_out: false,
            });
        };
        let changed = |activity: &AgentActivity| {
            activity.cursor > after_sequence
                || known_epoch.is_some_and(|epoch| activity.epoch != epoch)
                || matches!(
                    activity.state,
                    AgentState::Completed | AgentState::Failed | AgentState::Cancelled
                )
        };
        let update = timeout(Duration::from_secs(max_wait_seconds), async {
            loop {
                let activity = self.activity_since(id, after_sequence).await?;
                if changed(&activity) {
                    return Ok::<_, AgentError>(activity);
                }
                updates.changed().await.map_err(|_| AgentError::Backend)?;
            }
        })
        .await;
        let (activity, timed_out) = match update {
            Ok(result) => (result?, false),
            Err(_) => {
                let activity = self.activity_since(id, after_sequence).await?;
                let timed_out = !changed(&activity);
                (activity, timed_out)
            }
        };
        Ok(AgentActivityWait {
            activity,
            timed_out,
        })
    }

    /// Subscribe before reading the authoritative record, so a transition
    /// between the read and the wait cannot be lost. Recovered records never
    /// change, and therefore need no subscription.
    async fn subscribe(&self, id: &str) -> AgentResult<Option<watch::Receiver<()>>> {
        let entries = self.inner.entries.lock().await;
        if let Some(entry) = entries.get(id) {
            return Ok(Some(entry.updates.subscribe()));
        }
        if self.recovered().iter().any(|info| info.id == id) {
            return Ok(None);
        }
        Err(AgentError::NotFound)
    }

    /// Wait for a terminal or human-action state using notifications, not a
    /// second mutable snapshot. Timeout never cancels the worker.
    pub async fn wait(&self, id: &str, max_wait_seconds: u64) -> AgentResult<AgentWait> {
        if !(1..=MAX_WAIT_SECONDS).contains(&max_wait_seconds) {
            return Err(AgentError::Invalid);
        }
        let Some(mut updates) = self.subscribe(id).await? else {
            return Ok(AgentWait {
                agent: self.result(id).await?,
                timed_out: false,
            });
        };
        let update = timeout(Duration::from_secs(max_wait_seconds), async {
            loop {
                let agent = self.result(id).await?;
                if !matches!(agent.state, AgentState::Queued | AgentState::Running) {
                    return Ok::<_, AgentError>(agent);
                }
                updates.changed().await.map_err(|_| AgentError::Backend)?;
            }
        })
        .await;
        let (agent, timed_out) = match update {
            Ok(result) => (result?, false),
            Err(_) => {
                let agent = self.result(id).await?;
                let timed_out = matches!(agent.state, AgentState::Queued | AgentState::Running);
                (agent, timed_out)
            }
        };
        Ok(AgentWait { agent, timed_out })
    }
}
