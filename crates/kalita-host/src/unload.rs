/*!
 * Pure journal-folded context output tracker and unloading planner: mirrors
 * `kalita_core::State::context` metadata from `Record`s so live execution and
 * crash recovery make identical idle `plan()` and `Stop::Overflow` unloading
 * decisions while keeping the last three command outputs intact.
 */
use kalita_core::{Call, Json, Piece, Plan, Price, Record, RunStatus, Wire};
use std::collections::VecDeque;

/// Number of most-recent command outputs always protected from automatic unloading.
pub(crate) const KEEP_RECENT_OUTPUTS: usize = 3;

/// Default provider KV-cache time-to-live in seconds used to detect cold caches.
pub const DEFAULT_CACHE_TTL_SECS: u64 = 300;

/// Policy governing idle `plan()` unloading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnloadMode {
    /// Never invoke idle `plan()` unloading.
    Off,
    /// Evaluate `plan()` and emit `Event::Unload { applied: false }`, leaving context unchanged.
    #[default]
    Count,
    /// Evaluate `plan()`, apply `Input::Edit`, and emit `Event::Unload { applied: true }`.
    Apply,
}

/// Configuration for idle `plan()` unloading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UnloadConfig {
    pub mode: UnloadMode,
    pub price: Option<Price>,
    pub cache_ttl_s: u64,
}

impl Default for UnloadConfig {
    fn default() -> Self {
        Self {
            mode: UnloadMode::Count,
            price: None,
            cache_ttl_s: DEFAULT_CACHE_TTL_SECS,
        }
    }
}

/// Result of an idle `plan()` unloading check when unloading is worthwhile.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UnloadDecision {
    pub(crate) plan: Plan,
    pub(crate) edited_context: Vec<Json>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OutputMeta {
    call: Call,
    status: RunStatus,
    out: String,
    sent: u64,
    original_item: Json,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ItemMeta {
    Output(OutputMeta),
    Other,
}

/// Pure fold over [`Record`]s mirroring `kalita_core::State::context` 1-to-1.
#[derive(Clone, Debug, Default)]
pub(crate) struct UnloadTracker {
    context: Vec<ItemMeta>,
    tail: Vec<ItemMeta>,
    inbox: Vec<ItemMeta>,
    notes: Vec<ItemMeta>,
    last_good: Option<Vec<ItemMeta>>,
    calls: VecDeque<Call>,
    current_out: Option<String>,
}

impl UnloadTracker {
    /// Fold one persisted [`Record`] into the tracker.
    pub(crate) fn apply(&mut self, record: &Record) {
        match record {
            Record::Open(_) | Record::Cancel => {}
            Record::User { .. } => {
                self.inbox.push(ItemMeta::Other);
            }
            Record::Ask { meter, .. } => {
                self.settle(meter.is_some());
                for item in &mut self.context {
                    if let ItemMeta::Output(meta) = item {
                        meta.sent = meta.sent.saturating_add(1);
                    }
                }
            }
            Record::Reply(reply) => {
                self.last_good = None;
                self.tail = vec![ItemMeta::Other; reply.items.len()];
                self.calls = reply.calls.iter().cloned().collect();
                self.current_out = None;
            }
            Record::Begin { out, .. } => {
                self.current_out = Some(out.clone());
            }
            Record::End { status, item } => {
                let call = self.calls.pop_front();
                let out = self.current_out.take();
                // Only executed command outputs may be unloaded; preserve Unknown (Doctrine #10)
                // and Denied/NotRun explanations verbatim.
                let unloadable_status = matches!(
                    status,
                    RunStatus::Ok | RunStatus::Error | RunStatus::Interrupted
                );
                let meta = match (call, out) {
                    (Some(call), Some(out)) if unloadable_status => ItemMeta::Output(OutputMeta {
                        call,
                        status: *status,
                        out,
                        sent: 0,
                        original_item: item.clone(),
                    }),
                    _ => ItemMeta::Other,
                };
                self.tail.push(meta);
            }
            Record::Edit { head, tail, items } => {
                if self.last_good.is_none() {
                    self.last_good = Some(self.context.clone());
                }
                let end = self.context.len().saturating_sub(*tail);
                if *head <= end {
                    // `Core::splice` emits one contiguous `head..end` span even for non-adjacent
                    // edits; retain metadata 1-to-1 for any output inside the span whose JSON item
                    // was not modified, while marking edited or unloaded items as `Other`.
                    let mut prior_outputs: Vec<OutputMeta> = self.context[*head..end]
                        .iter()
                        .filter_map(|meta| match meta {
                            ItemMeta::Output(out) => Some(out.clone()),
                            ItemMeta::Other => None,
                        })
                        .collect();
                    let next_meta: Vec<ItemMeta> = items
                        .iter()
                        .map(|item| {
                            if let Some(pos) = prior_outputs
                                .iter()
                                .position(|out| &out.original_item == item)
                            {
                                ItemMeta::Output(prior_outputs.remove(pos))
                            } else {
                                ItemMeta::Other
                            }
                        })
                        .collect();
                    self.context.splice(*head..end, next_meta);
                }
            }
            Record::Revert { .. } => {
                self.context = self.last_good.take().unwrap_or_default();
                self.notes.push(ItemMeta::Other);
            }
            Record::Stop { .. } => {
                self.settle(false);
                self.current_out = None;
            }
        }
    }

    /// Fold a slice of persisted [`Record`]s into the tracker in order.
    pub(crate) fn apply_all(&mut self, records: &[Record]) {
        for record in records {
            self.apply(record);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.context.len()
    }

    /// Evaluate idle `kalita_core::plan()` unloading, protecting the last
    /// [`KEEP_RECENT_OUTPUTS`] outputs and all non-output / model-edited items.
    #[must_use]
    pub(crate) fn plan_unload(
        &self,
        context: &[Json],
        wire: &impl Wire,
        price: &Price,
        cold: bool,
    ) -> Option<UnloadDecision> {
        if context.len() != self.context.len() {
            return None;
        }
        let protected_from = self.protected_from();
        let mut pieces = Vec::with_capacity(context.len());
        let mut replacements: Vec<Option<Json>> = Vec::with_capacity(context.len());

        for (idx, (item, meta)) in context.iter().zip(&self.context).enumerate() {
            let tokens = estimate_tokens(item);
            if idx < protected_from
                && let ItemMeta::Output(out_meta) = meta
            {
                let replacement = unloaded_item(wire, out_meta);
                let link_tokens = estimate_tokens(&replacement);
                if link_tokens < tokens {
                    pieces.push(Piece {
                        tokens,
                        link: Some(link_tokens),
                        sent: out_meta.sent,
                    });
                    replacements.push(Some(replacement));
                    continue;
                }
            }
            pieces.push(Piece {
                tokens,
                link: None,
                sent: 0,
            });
            replacements.push(None);
        }

        let plan = kalita_core::plan(&pieces, price, cold)?;
        let mut edited_context = context.to_vec();
        let mut changed = false;

        for idx in plan.from..protected_from {
            if let Some(replacement) = replacements[idx].take() {
                edited_context[idx] = replacement;
                changed = true;
            }
        }

        changed.then_some(UnloadDecision {
            plan,
            edited_context,
        })
    }

    /// Unload every shrinkable command output outside the last [`KEEP_RECENT_OUTPUTS`]
    /// outputs as a `Stop::Overflow` fallback. Returns `None` if nothing can be unloaded.
    #[must_use]
    pub(crate) fn overflow_unload(&self, context: &[Json], wire: &impl Wire) -> Option<Vec<Json>> {
        if context.len() != self.context.len() {
            return None;
        }
        let protected_from = self.protected_from();
        let mut edited = context.to_vec();
        let mut changed = false;

        for idx in 0..protected_from {
            if let ItemMeta::Output(out_meta) = &self.context[idx] {
                let current_tokens = estimate_tokens(&context[idx]);
                let replacement = unloaded_item(wire, out_meta);
                if estimate_tokens(&replacement) < current_tokens {
                    edited[idx] = replacement;
                    changed = true;
                }
            }
        }

        changed.then_some(edited)
    }

    fn settle(&mut self, has_meter: bool) {
        let mut settled = std::mem::take(&mut self.tail);
        settled.append(&mut self.inbox);
        settled.append(&mut self.notes);
        if has_meter {
            settled.push(ItemMeta::Other);
        }
        if let Some(good) = &mut self.last_good {
            good.extend(settled.iter().cloned());
        }
        self.context.append(&mut settled);
    }

    /// Index of the first protected recent output (or `0` when fewer than
    /// `KEEP_RECENT_OUTPUTS + 1` outputs exist).
    fn protected_from(&self) -> usize {
        let output_indices: Vec<usize> = self
            .context
            .iter()
            .enumerate()
            .filter_map(|(idx, meta)| matches!(meta, ItemMeta::Output(_)).then_some(idx))
            .collect();
        if output_indices.len() > KEEP_RECENT_OUTPUTS {
            output_indices[output_indices.len() - KEEP_RECENT_OUTPUTS]
        } else {
            0
        }
    }
}

/// Deterministic token estimate for a single JSON context item.
#[must_use]
pub(crate) fn estimate_tokens(item: &Json) -> u64 {
    (item.to_string().len() as u64).div_ceil(4).max(1)
}

fn unloaded_item(wire: &impl Wire, meta: &OutputMeta) -> Json {
    wire.result(
        &meta.call,
        meta.status,
        &format!("[unloaded: full output in $KALITA_WORK/{}]", meta.out),
    )
}

#[cfg(test)]
mod tests;
