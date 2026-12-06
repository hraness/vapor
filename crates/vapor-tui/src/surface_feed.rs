//! Reduces transport frames on the terminal's input loop. Replay only changes newer than an HTTP read.
use crate::TuiState;
use serde::Deserialize;
use serde_json::Value;
use std::collections::VecDeque;
use vapor_app_core::pool_projection;
use vapor_proto::{HostId, PoolEvent, PoolSnapshot, TaskRecord};

#[derive(Deserialize)]
struct Frame {
    kind: String,
    #[serde(default)]
    sequence: u64,
    #[serde(default)]
    started_sequence: u64,
    #[serde(default)]
    status: u16,
    #[serde(default)]
    request: u64,
    #[serde(default)]
    refresh_generation: u64,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    resource: String,
    #[serde(default)]
    body: Value,
}

struct Change {
    sequence: u64,
    bytes: usize,
    event: PoolEvent,
    host: Option<HostId>,
}
#[derive(Default)]
pub struct SurfaceProjection {
    changes: VecDeque<Change>,
    bytes: usize,
    discarded_through: u64,
    denied: bool,
    pending_request: Option<u64>,
    generation_floor: u64,
}

#[derive(PartialEq, Eq, Debug)]
pub enum SurfaceUpdate {
    Applied,
    Snapshot,
    Refresh,
    Offline,
    Denied,
}

impl SurfaceProjection {
    /// Reject baselines that began before a successful user action, even when its WebSocket echo is delayed.
    pub fn after_mutation(&mut self, request: u64) {
        self.pending_request = Some(request);
    }

    pub fn receive(&mut self, state: &mut TuiState, bytes: &[u8]) -> Result<SurfaceUpdate, String> {
        let frame: Frame =
            serde_json::from_slice(bytes).map_err(|_| "invalid surface session message")?;
        if matches!(frame.status, 401..=403)
            && matches!(frame.kind.as_str(), "http" | "reconnecting")
        {
            self.denied = true;
            self.changes.clear();
            self.bytes = 0;
            let links = state.terminal_links;
            *state = TuiState::new(
                PoolSnapshot::default(),
                state.graphics_mode,
                state.rex_summary.clone(),
                state.daemon_label.clone(),
            );
            state.terminal_links = links;
            state.status_message = Some(format!(
                "Surface access requires authorization (HTTP {}).",
                frame.status
            ));
            return Ok(SurfaceUpdate::Denied);
        }
        if self.denied {
            return Ok(SurfaceUpdate::Denied);
        }
        match frame.kind.as_str() {
            "refresh_ack" => {
                if self
                    .pending_request
                    .is_some_and(|required| frame.request >= required)
                {
                    self.pending_request = None;
                    self.generation_floor = self.generation_floor.max(frame.refresh_generation);
                }
            }
            "event" => {
                // Non-pool notifications (e.g. an icon cache update) do not change these projections.
                let Ok((event, host)) = pool_projection::decode_value(frame.body, None) else {
                    return Ok(SurfaceUpdate::Applied);
                };
                if pool_projection::is_task_event(&event) {
                    pool_projection::apply_tasks(&mut state.tasks, event.clone(), host.as_ref())?;
                    state.present();
                } else {
                    pool_projection::apply(&mut state.snapshot, event.clone(), host.as_ref())?;
                    state.clamp_selections();
                }
                self.bytes += bytes.len();
                self.changes.push_back(Change {
                    sequence: frame.sequence,
                    bytes: bytes.len(),
                    event,
                    host,
                });
                while self.bytes > 4 * 1024 * 1024 || self.changes.len() > 128 {
                    let old = self.changes.pop_front().expect("queued change");
                    self.bytes -= old.bytes;
                    self.discarded_through = old.sequence;
                }
            }
            "http"
                if frame.resource == "snapshot"
                    && frame.status == 0
                    && frame.failure.as_deref() == Some("unavailable") =>
            {
                return Ok(SurfaceUpdate::Offline);
            }
            "http"
                if frame.status == 200
                    && matches!(frame.resource.as_str(), "snapshot" | "tasks") =>
            {
                if self.pending_request.is_some()
                    || frame.refresh_generation < self.generation_floor
                {
                    return Ok(SurfaceUpdate::Applied);
                }
                if frame.started_sequence < self.discarded_through {
                    return Ok(SurfaceUpdate::Refresh);
                }
                let replay = self
                    .changes
                    .iter()
                    .filter(|e| e.sequence > frame.started_sequence);
                if frame.resource == "snapshot" {
                    let mut next: PoolSnapshot = serde_json::from_value(frame.body)
                        .map_err(|_| "invalid surface pool snapshot")?;
                    for change in replay.filter(|e| !pool_projection::is_task_event(&e.event)) {
                        pool_projection::apply(
                            &mut next,
                            change.event.clone(),
                            change.host.as_ref(),
                        )?;
                    }
                    state.update_snapshot(next);
                    return Ok(SurfaceUpdate::Snapshot);
                } else {
                    let mut next: Vec<TaskRecord> = serde_json::from_value(frame.body)
                        .map_err(|_| "invalid surface tasks snapshot")?;
                    for change in replay.filter(|e| pool_projection::is_task_event(&e.event)) {
                        pool_projection::apply_tasks(
                            &mut next,
                            change.event.clone(),
                            change.host.as_ref(),
                        )?;
                    }
                    state.update_tasks(next);
                }
            }
            _ => {}
        }
        Ok(SurfaceUpdate::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state() -> TuiState {
        TuiState::new(
            PoolSnapshot::default(),
            crate::GraphicsMode::UnicodeTruecolor,
            "rex",
            "daemon",
        )
    }
    fn task(id: &str, host: &str) -> Value {
        json!({"id":id,"prompt":"body","title":id,"provider":"codex","cwd":"","project":"demo","rex_session":"","state":"exited","headline":"","created_at_secs":1,"updated_at_secs":2,"host_id":host})
    }
    fn deliver(
        p: &mut SurfaceProjection,
        state: &mut TuiState,
        frame: Value,
    ) -> Result<SurfaceUpdate, String> {
        p.receive(state, &serde_json::to_vec(&frame).unwrap())
    }
    #[test]
    fn replays_events_during_http_and_retains_other_host_after_removal() {
        let mut p = SurfaceProjection::default();
        let mut s = state();
        let base = json!({"kind":"http","resource":"tasks","status":200,"started_sequence":1,"sequence":4,"body":[task("same","a"),task("same","b")]});
        deliver(&mut p,&mut s,json!({"kind":"event","sequence":2,"body":{"type":"task_removed","task_id":"same","host_id":"a"}})).unwrap();
        deliver(&mut p, &mut s, base).unwrap();
        assert_eq!(s.tasks.len(), 1);
        assert_eq!(s.tasks[0].host_id.as_ref().unwrap().0, "b");
        s.draft = "title from previous workspace".into();
        deliver(
            &mut p,
            &mut s,
            json!({"kind":"http","resource":"tasks","status":402}),
        )
        .unwrap();
        assert!(s.tasks.is_empty());
        assert!(s.draft.is_empty());
        assert_eq!(
            deliver(
                &mut p,
                &mut s,
                json!({"kind":"http","resource":"tasks","status":200,"body":[task("private","b")]})
            )
            .unwrap(),
            SurfaceUpdate::Denied
        );
        assert!(s.tasks.is_empty());
    }
    #[test]
    fn acknowledged_mutation_survives_http_started_before_refresh() {
        let mut p = SurfaceProjection::default();
        let mut s = state();
        let baseline = |generation, title: &str| {
            let mut row = task("one", "a");
            row["title"] = json!(title);
            json!({"kind":"http","status":200,"resource":"tasks","refresh_generation":generation,"body":[row]})
        };
        deliver(&mut p, &mut s, baseline(0, "initial")).unwrap();
        let mut renamed = s.tasks[0].clone();
        renamed.title = "saved".into();
        s.accept_task(renamed);
        p.after_mutation(8);
        deliver(&mut p, &mut s, baseline(0, "stale")).unwrap();
        deliver(
            &mut p,
            &mut s,
            json!({"kind":"refresh_ack","request":7,"refresh_generation":3}),
        )
        .unwrap();
        deliver(&mut p, &mut s, baseline(3, "stale")).unwrap();
        assert_eq!(s.tasks[0].title, "saved");
        deliver(
            &mut p,
            &mut s,
            json!({"kind":"refresh_ack","request":9,"refresh_generation":4}),
        )
        .unwrap();
        deliver(&mut p, &mut s, baseline(3, "stale")).unwrap();
        assert_eq!(s.tasks[0].title, "saved");
        deliver(&mut p, &mut s, baseline(4, "later")).unwrap();
        assert_eq!(s.tasks[0].title, "later");
    }

    #[test]
    fn only_network_unavailability_admits_an_offline_snapshot() {
        let mut p = SurfaceProjection::default();
        let mut s = state();
        for (failure, expected) in [
            ("unavailable", SurfaceUpdate::Offline),
            ("invalid", SurfaceUpdate::Applied),
        ] {
            assert_eq!(
                deliver(
                    &mut p,
                    &mut s,
                    json!({"kind":"http","resource":"snapshot","status":0,"failure":failure})
                )
                .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn requests_new_baseline_when_the_replay_window_has_overflowed() {
        let mut p = SurfaceProjection::default();
        let mut s = state();
        for sequence in 1..=129 {
            deliver(&mut p,&mut s,json!({"kind":"event","sequence":sequence,"body":{"type":"task_removed","task_id":"not-present"}})).unwrap();
        }
        let stale = json!({"kind":"http","resource":"tasks","started_sequence":0,"status":200,"body":[task("stale","a")]});
        assert_eq!(
            deliver(&mut p, &mut s, stale).unwrap(),
            SurfaceUpdate::Refresh
        );
        assert!(s.tasks.is_empty());
    }
}
