//! The plans of a session. ACP can have several at once, but a Harness event only shows one, so
//! the one that changed last is shown.

use serde::{Deserialize, Serialize};

use crate::event::{EventKind, PlanContent};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Plans {
    /// The plans with their ids, the one shown last. The one plan of a v1 session that has no id
    /// has an empty one here.
    plans: Vec<(String, PlanContent)>,
}

impl Plans {
    pub(super) fn update(&mut self, id: String, plan: PlanContent) -> EventKind {
        self.forget(&id);
        self.plans.push((id, plan.clone()));
        EventKind::PlanUpdated { plan }
    }

    /// Removes a plan, and shows the one before it instead if it was the one shown. Without
    /// another, the plan is empty.
    pub(super) fn remove(&mut self, id: &str) -> Option<EventKind> {
        let (shown, _) = self.plans.last()?;
        let was_shown = shown == id;
        self.forget(id);
        was_shown.then(|| {
            let shown = self.plans.last().map(|(_, plan)| plan.clone());
            let plan = shown.unwrap_or(PlanContent::Steps { steps: Vec::new() });
            EventKind::PlanUpdated { plan }
        })
    }

    fn forget(&mut self, id: &str) {
        self.plans.retain(|(known, _)| known != id);
    }
}
