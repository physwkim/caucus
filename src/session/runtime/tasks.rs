//! The multiplexer's side of A2A tasks (`docs/design.md` §13): it holds the
//! [`TaskStore`](crate::a2a::store::TaskStore) and is the only publisher of
//! what the store changed (Invariant I-11).

use chrono::Utc;
use tracing::warn;

use super::Multiplexer;
use crate::a2a::store::Delta;
use crate::session::id::PanelId;

impl Multiplexer {
    /// Publish one task change the store has written. Every store mutation's
    /// [`Delta`] comes through here and nowhere else, so a subscriber sees
    /// each persisted change exactly once.
    pub(super) fn apply_task_delta(&mut self, delta: Delta) {
        self.events
            .publish_task(delta.tenant, delta.by, &delta.updates);
    }

    /// Move the tasks of a panel that came back under a new id (a restart, a
    /// resume) to `new`. `old` is `None` for a record written before panels
    /// carried their id.
    pub(crate) fn rebind_tasks(&mut self, old: Option<PanelId>, new: PanelId) {
        if let Some(old) = old.filter(|old| *old != new) {
            self.tasks.rebind(old, new);
        }
    }

    /// Fail the open tasks assigned to `panel`, which is gone for good
    /// (killed, or not brought back): their delegators must not wait for it.
    pub(crate) fn fail_tasks_of(&mut self, panel: PanelId, why: &str) {
        let deltas = self.tasks.fail_assigned_to(panel, why, Utc::now());
        if !deltas.is_empty() {
            warn!(%panel, tasks = deltas.len(), %why, "failed the open tasks of a panel");
        }
        for delta in deltas {
            self.apply_task_delta(delta);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a2a::model::{Message, Part, Role, StreamResponse, TaskState};
    use crate::a2a::store::{Actor, Principal};
    use crate::bench_support::cat_panel;
    use crate::mcp::events::PanelEvent;
    use crate::session::runtime::test_support::*;
    use tempfile::TempDir;
    use tokio::sync::broadcast;

    fn delegate(mux: &mut Multiplexer, tenant: PanelId) -> String {
        let message = Message {
            message_id: "m-1".into(),
            context_id: None,
            task_id: None,
            role: Role::User,
            parts: vec![Part::text("do it")],
            metadata: None,
            extensions: Vec::new(),
            reference_task_ids: Vec::new(),
        };
        let delta = mux
            .tasks
            .create(tenant, Principal::User, message, Utc::now())
            .unwrap();
        let id = delta.task_id.to_string();
        mux.apply_task_delta(delta);
        id
    }

    fn task_events(rx: &mut broadcast::Receiver<PanelEvent>) -> Vec<(Actor, StreamResponse)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                PanelEvent::Task { by, update, .. } => Some((by, *update)),
                _ => None,
            })
            .collect()
    }

    /// A new task reaches a `subscribe_events` subscriber as one `task`
    /// item, attributed to its delegator and addressed to its assignee.
    #[tokio::test]
    async fn a_task_change_is_published_on_the_event_feed() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let tenant = panel.id;
        mux.panels.push(panel);
        let mut rx = mux.events.subscriber().subscribe();
        let id = delegate(&mut mux, tenant);
        let events: Vec<PanelEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            matches!(events.as_slice(), [PanelEvent::Task { tenant: t, by: Actor::User, update, .. }]
                if *t == tenant && matches!(&**update, StreamResponse::Task(task) if task.id == id)),
            "{events:?}"
        );
        mux.shutdown();
    }

    /// Killing the assignee fails its open task, by caucus, and the failure
    /// is published.
    #[tokio::test]
    async fn killing_the_assignee_fails_its_open_tasks() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let tenant = panel.id;
        mux.panels.push(panel);
        let id = delegate(&mut mux, tenant);
        let mut rx = mux.events.subscriber().subscribe();
        mux.kill_panel(tenant).unwrap();
        assert_eq!(mux.tasks.get(&id).unwrap().state, TaskState::Failed);
        let events = task_events(&mut rx);
        assert!(
            matches!(events.as_slice(), [(Actor::Caucus, StreamResponse::StatusUpdate(u))]
                if u.status.state == TaskState::Failed),
            "{events:?}"
        );
        mux.shutdown();
    }

    /// Shutting the session down leaves open tasks open: `caucus resume`
    /// brings them back.
    #[tokio::test]
    async fn shutdown_keeps_open_tasks_open() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let tenant = panel.id;
        mux.panels.push(panel);
        let id = delegate(&mut mux, tenant);
        let root = mux.session.root_dir.clone();
        mux.shutdown();
        let reopened = crate::a2a::store::TaskStore::open(&root).unwrap();
        assert_eq!(reopened.get(&id).unwrap().state, TaskState::Submitted);
    }

    /// The session record keeps each panel's id, which resume moves the
    /// panel's tasks from.
    #[tokio::test]
    async fn the_session_record_keeps_panel_ids() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let id = panel.id;
        mux.panels.push(panel);
        let record = mux.build_record();
        assert_eq!(record.panels[0].panel_id, Some(id));
        mux.shutdown();
    }

    /// A panel back under a new id answers for its tasks; the old id no
    /// longer does.
    #[tokio::test]
    async fn rebind_moves_tasks_to_the_new_id() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let panel = cat_panel("worker");
        let old = panel.id;
        mux.panels.push(panel);
        let id = delegate(&mut mux, old);
        let new = PanelId::new();
        mux.rebind_tasks(Some(old), new);
        assert_eq!(mux.tasks.get(&id).unwrap().tenant, new);
        mux.rebind_tasks(None, PanelId::new());
        assert_eq!(
            mux.tasks.get(&id).unwrap().tenant,
            new,
            "no old id, no move"
        );
        mux.shutdown();
    }

    /// `restart_panel` moves the panel's tasks to the replacement. Spawning
    /// needs a real agent CLI; the test is skipped when none is on PATH.
    #[tokio::test]
    async fn restart_panel_moves_tasks_to_the_replacement() {
        let tmp = TempDir::new().unwrap();
        let mut mux = mux(&tmp);
        let Ok(old) = mux.spawn_panel("reviewer", None, None, None) else {
            eprintln!("skipping: no agent CLI on PATH");
            return;
        };
        let id = delegate(&mut mux, old);
        let new = mux.restart_panel(old).unwrap();
        let task = mux.tasks.get(&id).unwrap();
        assert_eq!(task.tenant, new);
        assert_eq!(
            task.state,
            TaskState::Submitted,
            "a restart does not fail it"
        );
        mux.shutdown();
    }
}
