//! Session ownership of delegation trees. Retiring a session never cancels
//! background work; settled leaves are archived immediately or on completion.
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

#[derive(Default)]
pub(super) struct DelegationSessions {
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    roots: HashMap<String, String>,
    retired: HashSet<String>,
}
impl DelegationSessions {
    pub(super) fn attach(&self, root: &str, session: &str) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .roots
            .insert(root.into(), session.into());
    }
    pub(super) fn session(&self, parent: &str) -> String {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .roots
            .get(parent)
            .cloned()
            .unwrap_or_else(|| parent.into())
    }
    pub(super) fn retire(&self, root: &str, agents: &abycore::Subagents) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retired
            .insert(root.into());
        self.reap(agents);
    }
    pub(super) fn reap(&self, agents: &abycore::Subagents) {
        let roots: Vec<_> = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retired
            .iter()
            .cloned()
            .collect();
        for root in &roots {
            agents.close_session(root);
        }
        // Drop retired roots once none of their descendants remain live so
        // `retired` and `roots` stay bounded over long-lived processes.
        let live = agents.list();
        let parents: HashMap<&str, &str> = live
            .iter()
            .map(|info| (info.id.as_str(), info.parent_id.as_str()))
            .collect();
        let mut active_roots = HashSet::new();
        for info in &live {
            let mut cursor = info.parent_id.as_str();
            while let Some(&next) = parents.get(cursor) {
                cursor = next;
            }
            active_roots.insert(cursor);
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for root in roots {
            if !active_roots.contains(root.as_str()) {
                state.retired.remove(&root);
                state.roots.remove(&root);
            }
        }
    }
}
