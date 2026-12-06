//! Request-scoped screen-context reuse.
//!
//! Opening Waey starts a best-effort UIA capture before the user submits a
//! message. The resulting snapshot can be reused only for a short window
//! and only for the same target HWND. This preserves a responsive first prompt
//! without silently falling back to an old desktop state after a failed capture.

use super::ScreenContextSnapshot;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const PREFETCH_FRESHNESS_WINDOW: Duration = Duration::from_secs(20);
const IN_FLIGHT_WAIT_TIMEOUT: Duration = Duration::from_millis(3_500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ContextTarget(Option<isize>);

struct CachedSnapshot {
    target: ContextTarget,
    captured_at: Instant,
    snapshot: ScreenContextSnapshot,
}

#[derive(Default)]
struct CacheState {
    snapshot: Option<CachedSnapshot>,
    in_flight: Option<ContextTarget>,
}

struct CacheInner {
    state: Mutex<CacheState>,
    completed: Condvar,
}

/// Coordinates the overlay prefetch and the prompt-time capture.
///
/// A single native UIA worker services the application, so allowing concurrent
/// capture requests would turn a useful prefetch into a misleading "busy"
/// failure. This cache serializes the two callers and never returns a snapshot
/// once it is older than [`PREFETCH_FRESHNESS_WINDOW`]. The opening snapshot is
/// consumed by the first prompt, so later prompts cannot reuse an old tree.
#[derive(Clone)]
pub struct ScreenContextCache {
    inner: Arc<CacheInner>,
}

impl Default for ScreenContextCache {
    fn default() -> Self {
        Self {
            inner: Arc::new(CacheInner {
                state: Mutex::new(CacheState::default()),
                completed: Condvar::new(),
            }),
        }
    }
}

impl ScreenContextCache {
    /// Returns a request-safe cached snapshot for this exact target window.
    pub fn take_fresh(&self, target_window_handle: Option<isize>) -> Option<ScreenContextSnapshot> {
        let target = ContextTarget(target_window_handle);
        let mut state = self.inner.state.lock().ok()?;
        let cached = state.snapshot.as_ref()?;

        if cached.target != target {
            return None;
        }

        if cached.captured_at.elapsed() > PREFETCH_FRESHNESS_WINDOW {
            state.snapshot = None;
            return None;
        }

        state.snapshot.take().map(|cached| cached.snapshot)
    }

    /// Marks a capture as in flight. `false` means another capture must finish
    /// first; callers should wait rather than competing for the UIA worker.
    pub fn try_begin_capture(&self, target_window_handle: Option<isize>) -> Result<bool, String> {
        let target = ContextTarget(target_window_handle);
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| "Screen context cache lock was poisoned.".to_string())?;

        if state.in_flight.is_some() {
            return Ok(false);
        }

        if state
            .snapshot
            .as_ref()
            .is_some_and(|cached| cached.target != target)
        {
            state.snapshot = None;
        }

        state.in_flight = Some(target);
        Ok(true)
    }

    /// Stores a successful capture or clears a same-target cached result after
    /// an error. Clearing is intentional: the caller must see the fresh-capture
    /// failure instead of receiving a previous screen state.
    pub fn finish_prefetch(
        &self,
        target_window_handle: Option<isize>,
        result: &Result<Option<ScreenContextSnapshot>, String>,
    ) {
        self.finish_capture(target_window_handle, result, true);
    }

    fn finish_capture(
        &self,
        target_window_handle: Option<isize>,
        result: &Result<Option<ScreenContextSnapshot>, String>,
        store_for_first_prompt: bool,
    ) {
        let target = ContextTarget(target_window_handle);

        if let Ok(mut state) = self.inner.state.lock() {
            if state.in_flight != Some(target) {
                return;
            }
            state.in_flight = None;

            match result {
                Ok(Some(snapshot)) if store_for_first_prompt => {
                    state.snapshot = Some(CachedSnapshot {
                        target,
                        captured_at: Instant::now(),
                        snapshot: snapshot.clone(),
                    });
                }
                Ok(_) | Err(_) => {
                    if state
                        .snapshot
                        .as_ref()
                        .is_some_and(|cached| cached.target == target)
                    {
                        state.snapshot = None;
                    }
                }
            }
        }

        self.inner.completed.notify_all();
    }

    /// Uses a very recent prefetch when permitted; otherwise waits for an
    /// already-running collection or starts a new collection itself.
    pub fn capture_or_reuse<F>(
        &self,
        target_window_handle: Option<isize>,
        may_reuse_prefetch: bool,
        collector: F,
    ) -> Result<Option<ScreenContextSnapshot>, String>
    where
        F: FnOnce() -> Result<Option<ScreenContextSnapshot>, String>,
    {
        if may_reuse_prefetch {
            if let Some(snapshot) = self.take_fresh(target_window_handle) {
                return Ok(Some(snapshot));
            }
        }

        let mut collector = Some(collector);
        for _ in 0..2 {
            if self.try_begin_capture(target_window_handle)? {
                let result = collector
                    .take()
                    .expect("screen context collector is consumed once")(
                );
                self.finish_capture(target_window_handle, &result, false);
                return result;
            }

            self.wait_for_in_flight_capture()?;

            if may_reuse_prefetch {
                if let Some(snapshot) = self.take_fresh(target_window_handle) {
                    return Ok(Some(snapshot));
                }
            }
        }

        Err("UI Automation is still collecting screen context for another request.".to_string())
    }

    fn wait_for_in_flight_capture(&self) -> Result<(), String> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| "Screen context cache lock was poisoned.".to_string())?;

        while state.in_flight.is_some() {
            let (next_state, timeout) = self
                .inner
                .completed
                .wait_timeout(state, IN_FLIGHT_WAIT_TIMEOUT)
                .map_err(|_| "Screen context cache lock was poisoned.".to_string())?;
            state = next_state;

            if timeout.timed_out() && state.in_flight.is_some() {
                return Err(
                    "UI Automation is still collecting screen context; try again in a moment."
                        .to_string(),
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ScreenContextCache;
    use crate::screen_intelligence::{ScreenContextDiagnostics, ScreenContextSnapshot};

    fn opening_snapshot() -> ScreenContextSnapshot {
        ScreenContextSnapshot {
            schema_version: 2,
            platform: "windows".to_string(),
            active_window_title: Some("Target app".to_string()),
            active_app_name: None,
            selected_text: Some("Selected before Waey opened".to_string()),
            selected_text_source: Some("uia".to_string()),
            captured_at: 1,
            region: None,
            cursor: None,
            active_window_bounds: None,
            focused_element: None,
            pointed_element: None,
            visible_windows: Vec::new(),
            elements: Vec::new(),
            diagnostics: ScreenContextDiagnostics::default(),
        }
    }

    #[test]
    fn only_one_collection_can_run_at_a_time() {
        let cache = ScreenContextCache::default();

        assert!(cache
            .try_begin_capture(Some(10))
            .expect("start first capture"));
        assert!(!cache
            .try_begin_capture(Some(20))
            .expect("observe in-flight capture"));

        let failure = Err("collector failed".to_string());
        cache.finish_prefetch(Some(10), &failure);

        assert!(cache
            .try_begin_capture(Some(20))
            .expect("start after completion"));
    }

    #[test]
    fn opening_snapshot_is_used_once_for_the_target_window() {
        let cache = ScreenContextCache::default();
        assert!(cache.try_begin_capture(Some(10)).expect("start prefetch"));
        cache.finish_prefetch(Some(10), &Ok(Some(opening_snapshot())));

        assert!(cache.take_fresh(Some(20)).is_none());
        let first = cache
            .capture_or_reuse(Some(10), true, || {
                panic!("first prompt should use prefetch")
            })
            .expect("first prompt")
            .expect("prefetched snapshot");
        assert_eq!(
            first.selected_text.as_deref(),
            Some("Selected before Waey opened")
        );

        let second = cache
            .capture_or_reuse(Some(10), true, || Ok(None))
            .expect("second prompt");
        assert!(second.is_none());
    }

    #[test]
    fn switching_target_discards_the_previous_opening_snapshot() {
        let cache = ScreenContextCache::default();
        assert!(cache.try_begin_capture(Some(10)).expect("start prefetch"));
        cache.finish_prefetch(Some(10), &Ok(Some(opening_snapshot())));

        assert!(cache.try_begin_capture(Some(20)).expect("switch target"));
        assert!(cache.take_fresh(Some(10)).is_none());
    }
}
