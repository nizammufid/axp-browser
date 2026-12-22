//! Observation consistency and settle-barrier helpers for `SocketPairAdapter`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axp_browser_ipc::{HostToRenderer, RendererToHost, WireObservation};

use super::adapter::SocketPairAdapter;
use super::wire_codec::unexpected_or_error;
use crate::adapter::{EngineAdapter, SettledState};
use crate::cache::{
    DEFAULT_SETTLE_MAX_WAIT_MS, DEFAULT_SETTLE_QUIET_WINDOW_MS, ObserveConsistency,
    SETTLE_POLL_BACKOFF,
};
use crate::error::HostError;

/// Document epoch and last event-loop tick of each frame that was asked to settle.
pub(super) type FrameClocks = HashMap<u64, (u64, Instant)>;

impl SocketPairAdapter {
    /// Observe `frame_id` honoring `ObserveConsistency` against the local cache.
    pub async fn observe_with_consistency(
        &self,
        frame_id: u64,
        consistency: ObserveConsistency,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        match consistency {
            ObserveConsistency::Cached => {
                if let Some(cached) = self
                    .state
                    .lock()
                    .await
                    .cache
                    .get(frame_id)
                    .filter(|entry| entry.max_nodes == max_nodes)
                {
                    return Ok(WireObservation::Patch(cached.patch.clone()));
                }
                self.observe(frame_id, None, max_nodes).await
            }
            ObserveConsistency::Consistent => {
                self.observe_consistent_with_cache(frame_id, max_nodes)
                    .await
            }
            ObserveConsistency::Settled => {
                let last_known_rev = self
                    .state
                    .lock()
                    .await
                    .cache
                    .get(frame_id)
                    .map_or(0, |entry| entry.mutation_seq);
                self.poll_until_settled(frame_id, last_known_rev).await?;
                self.observe_consistent_with_cache(frame_id, max_nodes)
                    .await
            }
        }
    }

    async fn poll_until_settled(
        &self,
        frame_id: u64,
        last_known_rev: u64,
    ) -> Result<(), HostError> {
        let quiet_window = Duration::from_millis(DEFAULT_SETTLE_QUIET_WINDOW_MS);
        let deadline = Instant::now() + Duration::from_millis(DEFAULT_SETTLE_MAX_WAIT_MS);
        let mut last_sig: Option<(u64, u64, u64)> = None;
        let mut quiet_since: Option<Instant> = None;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            let settled = tokio::time::timeout(
                remaining,
                self.wait_settled_rpc(frame_id, DEFAULT_SETTLE_QUIET_WINDOW_MS, remaining_ms),
            )
            .await
            .map_err(|_| HostError::RendererUnresponsive { last_known_rev })??;

            let sleep_cap = if settled.settled {
                if quiet_window.is_zero() {
                    return Ok(());
                }
                let sig = (settled.document_epoch, settled.mutation_seq, settled.cursor);
                let since = match (last_sig == Some(sig), quiet_since) {
                    (true, Some(s)) => s,
                    _ => {
                        last_sig = Some(sig);
                        Instant::now()
                    }
                };
                quiet_since = Some(since);
                let elapsed = since.elapsed();
                if elapsed >= quiet_window {
                    return Ok(());
                }
                quiet_window
                    .saturating_sub(elapsed)
                    .min(SETTLE_POLL_BACKOFF)
            } else {
                last_sig = None;
                quiet_since = None;
                SETTLE_POLL_BACKOFF
            };

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            tokio::time::sleep(remaining.min(sleep_cap)).await;
        }
    }

    async fn observe_consistent_with_cache(
        &self,
        frame_id: u64,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        let (confirm_timeout, last_known_rev) = {
            let state = self.state.lock().await;
            let rev = state
                .cache
                .get(frame_id)
                .map_or(0, |entry| entry.mutation_seq);
            (state.cache.confirm_timeout(), rev)
        };
        let wm = tokio::time::timeout(confirm_timeout, self.watermark(frame_id))
            .await
            .map_err(|_| HostError::RendererUnresponsive { last_known_rev })??;
        let mut state = self.state.lock().await;
        if let Some(c) = state
            .cache
            .get_if_fresh(frame_id, wm.document_epoch, wm.mutation_seq)
            .filter(|entry| entry.max_nodes == max_nodes)
        {
            return Ok(WireObservation::Patch(c.patch.clone()));
        }
        state.cache.invalidate_frame(frame_id);
        drop(state);
        tokio::time::timeout(confirm_timeout, self.observe(frame_id, None, max_nodes))
            .await
            .map_err(|_| HostError::RendererUnresponsive { last_known_rev })?
    }

    pub(super) async fn wait_settled_rpc(
        &self,
        frame_id: u64,
        quiet_window_ms: u64,
        max_wait_ms: u64,
    ) -> Result<SettledState, HostError> {
        // Stop just before the caller's own deadline so slow scripts end as "not settled".
        let budget = Duration::from_millis(max_wait_ms).saturating_sub(SETTLE_POLL_BACKOFF);
        let caught_up = if budget.is_zero() {
            true
        } else {
            match tokio::time::timeout(budget, self.advance_frame_clock(frame_id)).await {
                Ok(advanced) => {
                    advanced?;
                    true
                }
                Err(_) => false,
            }
        };
        match self
            .call(HostToRenderer::WaitSettled {
                frame_id,
                quiet_window_ms,
                max_wait_ms,
            })
            .await?
        {
            RendererToHost::Settled {
                frame_id,
                document_epoch,
                mutation_seq,
                cursor,
                settled,
            } => Ok(SettledState {
                frame_id,
                document_epoch,
                mutation_seq,
                cursor,
                settled: settled && caught_up,
            }),
            other => Err(unexpected_or_error(other, "Settled")),
        }
    }

    /// Run the page's event loop up to the current time: fire due timers, then fetch and run
    /// scripts the page added.
    async fn advance_frame_clock(&self, frame_id: u64) -> Result<(), HostError> {
        let elapsed_ms = {
            let mut guard = self.state.lock().await;
            let state = &mut *guard;
            state.clocks.retain(|id, _| state.frames.contains_key(id));
            let Some(epoch) = state.frames.get(&frame_id).map(|meta| meta.document_epoch) else {
                return Ok(());
            };
            let now = Instant::now();
            let clock = state.clocks.entry(frame_id).or_insert((epoch, now));
            if clock.0 != epoch {
                *clock = (epoch, now);
            }
            let elapsed_ms =
                u64::try_from(now.duration_since(clock.1).as_millis()).unwrap_or(u64::MAX);
            // Keep the sub-millisecond remainder for the next tick.
            clock.1 += Duration::from_millis(elapsed_ms);
            elapsed_ms
        };
        let tick = self.tick_frame(frame_id, elapsed_ms).await?;
        if !tick.pending_subresources.is_empty() {
            self.drain_subresources(frame_id, tick.pending_subresources)
                .await?;
        }
        Ok(())
    }
}
