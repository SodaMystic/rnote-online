//! Fair, per-user collaborative undo/redo history keyed by durable collaboration UUIDs.
use super::Engine;
use super::collaboration::{CollaborationState, StrokeDigest};
use crate::WidgetFlags;
use crate::store::{PendingCollabRecord, chrono_comp::StrokeLayer};
use crate::strokes::Stroke;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;

/// Maximum number of undo entries retained during collaboration.
pub const MAX_UNDO_LEN: usize = 100;
/// Maximum total unique raw `BitmapImage` payload bytes retained across checkpoint and stacks.
pub const MAX_UNDO_BITMAP_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct StrokeSnap {
    pub stroke: Arc<Stroke>,
    pub layer: StrokeLayer,
    pub chrono_t: Option<u32>,
    pub(crate) digest: StrokeDigest,
}

impl StrokeSnap {
    pub fn content_eq(&self, other: &Self) -> bool {
        self.digest.eq_content(&other.digest)
    }
}

#[derive(Debug, Clone)]
pub struct StrokeDelta {
    pub id: String,
    pub before: Option<StrokeSnap>,
    pub after: Option<StrokeSnap>,
    pub skipped_on_undo: bool,
}

#[derive(Debug, Clone)]
pub struct UndoEntry {
    pub ops: Vec<StrokeDelta>,
    pub coalesce: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoApplyOutcome {
    Applied,
    PartialSkipped(usize),
    AllSkipped,
    Empty,
}

fn opt_digest_content_eq(a: Option<&StrokeDigest>, b: Option<&StrokeDigest>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_content(b),
        (None, None) => true,
        _ => false,
    }
}

fn opt_snap_content_eq(a: Option<&StrokeSnap>, b: Option<&StrokeSnap>) -> bool {
    opt_digest_content_eq(a.map(|s| &s.digest), b.map(|s| &s.digest))
}

fn bitmap_bytes(stroke: &Arc<Stroke>) -> usize {
    match stroke.as_ref() {
        Stroke::BitmapImage(bi) => bi.image.data.len(),
        _ => 0,
    }
}

fn entry_has_bitmap(entry: &UndoEntry) -> bool {
    entry.ops.iter().any(|op| {
        op.before
            .as_ref()
            .is_some_and(|s| matches!(s.stroke.as_ref(), Stroke::BitmapImage(_)))
            || op
                .after
                .as_ref()
                .is_some_and(|s| matches!(s.stroke.as_ref(), Stroke::BitmapImage(_)))
    })
}

/// Per-user collaborative undo/redo history.
///
/// Tracks only the local user's committed operations against a logical (non-trashed)
/// document checkpoint so remote edits are never overwritten or lost during undo/redo.
#[derive(Debug, Default)]
pub struct CollabHistory {
    checkpoint: BTreeMap<String, StrokeSnap>,
    undo_stack: VecDeque<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
}

impl CollabHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.checkpoint.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Updates the internal checkpoint to match the current logical non-trashed state
    /// without recording an undo entry or clearing the redo stack.
    ///
    /// Call after `join`, `apply_resilient`, and `merge_resync`.
    pub fn sync_checkpoint(&mut self, engine: &Engine, state: &mut CollaborationState) {
        if let Ok(snapshot) = state.snapshot_live(engine) {
            self.checkpoint = snapshot;
        }
    }

    /// Diffs the current logical non-trashed state against `self.checkpoint` and records
    /// a new (or coalesced) undo entry.
    ///
    /// Must be called **before** `purge_trashed_strokes()` and **before** `apply_resilient()`.
    /// Returns `true` if a non-empty delta was recorded or merged.
    pub fn record_local_changes(
        &mut self,
        engine: &Engine,
        state: &mut CollaborationState,
        mode: PendingCollabRecord,
    ) -> bool {
        let Ok(current) = state.snapshot_live(engine) else {
            return false;
        };

        let mut ops = Vec::new();

        for (id, before_snap) in &self.checkpoint {
            match current.get(id) {
                Some(after_snap) => {
                    if !before_snap.content_eq(after_snap) {
                        ops.push(StrokeDelta {
                            id: id.clone(),
                            before: Some(before_snap.clone()),
                            after: Some(after_snap.clone()),
                            skipped_on_undo: false,
                        });
                    }
                }
                None => {
                    ops.push(StrokeDelta {
                        id: id.clone(),
                        before: Some(before_snap.clone()),
                        after: None,
                        skipped_on_undo: false,
                    });
                }
            }
        }

        for (id, after_snap) in &current {
            if !self.checkpoint.contains_key(id) {
                ops.push(StrokeDelta {
                    id: id.clone(),
                    before: None,
                    after: Some(after_snap.clone()),
                    skipped_on_undo: false,
                });
            }
        }

        if ops.is_empty() {
            return false;
        }

        // Keep ops sorted by durable ID so Coalesce ID-set comparison is exact and O(k).
        ops.sort_by(|a, b| a.id.cmp(&b.id));

        let coalesce = mode == PendingCollabRecord::Coalesce;
        let can_merge = coalesce
            && self.undo_stack.back().is_some_and(|back| {
                back.ops.len() == ops.len()
                    && back.ops.iter().zip(ops.iter()).all(|(a, b)| a.id == b.id)
            });

        if can_merge {
            let back = self
                .undo_stack
                .back_mut()
                .expect("checked back().is_some()");
            for (existing, incoming) in back.ops.iter_mut().zip(ops.into_iter()) {
                existing.after = incoming.after;
                existing.skipped_on_undo = false;
            }
            back.coalesce = true;
            let all_noop = back
                .ops
                .iter()
                .all(|op| opt_snap_content_eq(op.before.as_ref(), op.after.as_ref()));
            if all_noop {
                self.undo_stack.pop_back();
            }
            self.redo_stack.clear();
        } else {
            self.undo_stack.push_back(UndoEntry { ops, coalesce });
            self.redo_stack.clear();
        }

        self.checkpoint = current;
        self.trim_history_with_budget(MAX_UNDO_LEN, MAX_UNDO_BITMAP_BYTES);
        true
    }

    /// Undoes the local user's most recent operation without clobbering concurrent remote edits.
    pub fn undo(
        &mut self,
        engine: &mut Engine,
        state: &mut CollaborationState,
    ) -> (WidgetFlags, UndoApplyOutcome) {
        let Some(mut entry) = self.undo_stack.pop_back() else {
            return (WidgetFlags::default(), UndoApplyOutcome::Empty);
        };

        let _ = state.refresh_cache_pub(engine);

        let mut flags = WidgetFlags::default();
        let mut applied_count = 0usize;
        let mut skipped_count = 0usize;

        for delta in &mut entry.ops {
            let cur = state.live_digest(engine, &delta.id);
            let before_digest = delta.before.as_ref().map(|s| &s.digest);
            let after_digest = delta.after.as_ref().map(|s| &s.digest);

            if opt_digest_content_eq(cur.as_ref(), after_digest) {
                match &delta.before {
                    Some(snap) => {
                        flags |= state.apply_local_upsert_with_id(
                            engine,
                            &delta.id,
                            Arc::clone(&snap.stroke),
                            snap.layer,
                            snap.chrono_t,
                        );
                    }
                    None => {
                        flags |= state.apply_local_delete_with_id(engine, &delta.id);
                    }
                }
                delta.skipped_on_undo = false;
                applied_count += 1;
            } else if delta.before.is_none() && delta.after.is_some() && cur.is_none() {
                // Local creation was already deleted remotely: silent no-op on undo,
                // and mark skipped so redo will NOT resurrect the remote deletion.
                delta.skipped_on_undo = true;
            } else if opt_digest_content_eq(cur.as_ref(), before_digest) {
                // Already in the undone state; no-op without warning.
            } else {
                // Conflict with another user's edit: preserve their work.
                delta.skipped_on_undo = true;
                skipped_count += 1;
            }
        }

        if applied_count > 0 {
            flags |= engine.current_pen_update_state()
                | engine.doc_resize_autoexpand()
                | engine.update_rendering_current_viewport();
            flags.store_modified = true;
            flags.redraw = true;
        }

        self.redo_stack.push(entry);
        self.sync_checkpoint(engine, state);

        let outcome = if skipped_count == 0 {
            UndoApplyOutcome::Applied
        } else if applied_count == 0 {
            UndoApplyOutcome::AllSkipped
        } else {
            UndoApplyOutcome::PartialSkipped(skipped_count)
        };

        (flags, outcome)
    }

    /// Redoes the local user's most recently undone operation without resurrecting
    /// remotely deleted creations or overwriting concurrent remote edits.
    pub fn redo(
        &mut self,
        engine: &mut Engine,
        state: &mut CollaborationState,
    ) -> (WidgetFlags, UndoApplyOutcome) {
        let Some(mut entry) = self.redo_stack.pop() else {
            return (WidgetFlags::default(), UndoApplyOutcome::Empty);
        };

        let _ = state.refresh_cache_pub(engine);

        let mut flags = WidgetFlags::default();
        let mut applied_count = 0usize;
        let mut skipped_count = 0usize;

        for delta in &mut entry.ops {
            if delta.skipped_on_undo {
                continue;
            }

            let cur = state.live_digest(engine, &delta.id);
            let before_digest = delta.before.as_ref().map(|s| &s.digest);
            let after_digest = delta.after.as_ref().map(|s| &s.digest);

            if opt_digest_content_eq(cur.as_ref(), before_digest) {
                match &delta.after {
                    Some(snap) => {
                        flags |= state.apply_local_upsert_with_id(
                            engine,
                            &delta.id,
                            Arc::clone(&snap.stroke),
                            snap.layer,
                            snap.chrono_t,
                        );
                    }
                    None => {
                        flags |= state.apply_local_delete_with_id(engine, &delta.id);
                    }
                }
                delta.skipped_on_undo = false;
                applied_count += 1;
            } else if opt_digest_content_eq(cur.as_ref(), after_digest) {
                // Already in the redone state; no-op.
            } else {
                // Conflict with another user's edit: preserve their work.
                skipped_count += 1;
            }
        }

        if applied_count > 0 {
            flags |= engine.current_pen_update_state()
                | engine.doc_resize_autoexpand()
                | engine.update_rendering_current_viewport();
            flags.store_modified = true;
            flags.redraw = true;
        }

        self.undo_stack.push_back(entry);
        self.sync_checkpoint(engine, state);

        let outcome = if skipped_count == 0 {
            UndoApplyOutcome::Applied
        } else if applied_count == 0 {
            UndoApplyOutcome::AllSkipped
        } else {
            UndoApplyOutcome::PartialSkipped(skipped_count)
        };

        (flags, outcome)
    }

    fn total_unique_bitmap_bytes(&self) -> usize {
        // Seed with checkpoint pointers so live strokes already held by `StrokeStore`
        // are not double-counted as extra undo memory overhead.
        let mut seen: HashSet<*const Stroke> = self
            .checkpoint
            .values()
            .filter(|snap| bitmap_bytes(&snap.stroke) > 0)
            .map(|snap| Arc::as_ptr(&snap.stroke))
            .collect();
        let mut total = 0usize;
        let mut count = |snap: &StrokeSnap| {
            let bytes = bitmap_bytes(&snap.stroke);
            if bytes > 0 && seen.insert(Arc::as_ptr(&snap.stroke)) {
                total = total.saturating_add(bytes);
            }
        };
        for entry in &self.undo_stack {
            for op in &entry.ops {
                if let Some(s) = &op.before {
                    count(s);
                }
                if let Some(s) = &op.after {
                    count(s);
                }
            }
        }
        for entry in &self.redo_stack {
            for op in &entry.ops {
                if let Some(s) = &op.before {
                    count(s);
                }
                if let Some(s) = &op.after {
                    count(s);
                }
            }
        }
        total
    }

    pub(crate) fn trim_history_with_budget(&mut self, max_len: usize, max_bitmap_bytes: usize) {
        while self.undo_stack.len() > max_len {
            self.undo_stack.pop_front();
        }
        while self.total_unique_bitmap_bytes() > max_bitmap_bytes {
            if let Some(idx) = self.undo_stack.iter().position(entry_has_bitmap) {
                self.undo_stack.remove(idx);
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::collaboration::{SharedStroke, StrokeChanges};
    use crate::store::StrokeKey;
    use crate::strokes::{BitmapImage, ShapeStroke, TextStroke};
    use p2d::glamx::DAffine2;
    use p2d::math::Vector2;
    use p2d::shape::Cuboid;
    use rnote_compose::shapes::Rectangle;
    use std::time::Instant;

    fn add_shape(engine: &mut Engine, stroke_width: f64) -> StrokeKey {
        let mut s = ShapeStroke::default();
        s.style.set_stroke_width(stroke_width);
        engine.store.insert_stroke(Stroke::ShapeStroke(s), None)
    }

    fn add_text(engine: &mut Engine, text: &str) -> StrokeKey {
        let s = TextStroke::new(text.to_string(), Vector2::ZERO, Default::default());
        engine.store.insert_stroke(Stroke::TextStroke(s), None)
    }

    fn make_bitmap(width: u32, height: u32, fill: u8) -> Stroke {
        use crate::Image;
        use crate::image::ImageMemoryFormat;

        let len = (width as usize) * (height as usize) * 4;
        let rect = Rectangle {
            cuboid: Cuboid::new(Vector2::new(width as f64 * 0.5, height as f64 * 0.5)),
            affine: DAffine2::IDENTITY,
        };
        Stroke::BitmapImage(BitmapImage {
            image: Image {
                data: glib::Bytes::from_owned(vec![fill; len]),
                rectangle: rect,
                pixel_width: width,
                pixel_height: height,
                memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
            },
            rectangle: rect,
        })
    }

    fn setup_pair() -> anyhow::Result<(Engine, CollaborationState, CollabHistory, Engine, CollaborationState)>
    {
        let mut a = Engine::default();
        let _ = a.begin_collaboration();
        let mut sa = CollaborationState::default();
        let initial = sa.seed(&a)?;
        let mut ha = CollabHistory::new();
        ha.sync_checkpoint(&a, &mut sa);

        let mut b = Engine::default();
        let _ = b.begin_collaboration();
        let mut sb = CollaborationState::default();
        let _ = sb.join_with_render(&mut b, initial, false)?;

        Ok((a, sa, ha, b, sb))
    }

    fn sync_a_to_b(
        a: &Engine,
        sa: &mut CollaborationState,
        b: &mut Engine,
        sb: &mut CollaborationState,
    ) -> anyhow::Result<()> {
        let changes = sa.changes(a)?;
        let _ = sb.apply_resilient(b, changes, false)?;
        Ok(())
    }

    fn sync_b_to_a(
        b: &Engine,
        sb: &mut CollaborationState,
        a: &mut Engine,
        sa: &mut CollaborationState,
        ha: &mut CollabHistory,
    ) -> anyhow::Result<()> {
        let changes = sb.changes(b)?;
        let _ = sa.apply_resilient(a, changes, false)?;
        ha.sync_checkpoint(a, sa);
        Ok(())
    }

    fn shape_width(engine: &Engine, key: StrokeKey) -> Option<f64> {
        match engine.store.get_stroke_ref(key)? {
            Stroke::ShapeStroke(s) => Some(s.style.stroke_width()),
            _ => None,
        }
    }

    fn live_text(engine: &Engine, key: StrokeKey) -> Option<String> {
        match engine.store.get_stroke_ref(key)? {
            Stroke::TextStroke(t) => Some(t.text.clone()),
            _ => None,
        }
    }

    #[test]
    fn undo_redo_only_affects_local_stroke_leaving_remote_untouched() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, mut b, mut sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 2.0);
        let id1 = sa.stroke_id(k1).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        let k2 = add_shape(&mut b, 5.0);
        let id2 = sb.stroke_id(k2).to_owned();
        sync_b_to_a(&b, &mut sb, &mut a, &mut sa, &mut ha)?;
        assert_eq!(a.store.stroke_keys_unordered().len(), 2);

        let (flags, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(flags.store_modified);
        assert!(sa.live_digest(&a, &id1).is_none());
        assert!(sa.live_digest(&a, &id2).is_some());
        assert_eq!(a.store.stroke_keys_unordered().len(), 1);

        let (flags, outcome) = ha.redo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(flags.store_modified);
        assert!(sa.live_digest(&a, &id1).is_some());
        assert!(sa.live_digest(&a, &id2).is_some());
        assert_eq!(a.store.stroke_keys_unordered().len(), 2);
        Ok(())
    }

    #[test]
    fn redo_stack_survives_remote_apply_resilient() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, mut b, mut sb) = setup_pair()?;

        let _k1 = add_shape(&mut a, 1.0);
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(ha.can_redo());

        let _remote = add_shape(&mut b, 9.0);
        sync_b_to_a(&b, &mut sb, &mut a, &mut sa, &mut ha)?;
        assert!(ha.can_redo());

        let (_, outcome) = ha.redo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert_eq!(a.store.stroke_keys_unordered().len(), 2);
        Ok(())
    }

    #[test]
    fn conflict_create_then_remote_edit_preserves_remote_edit() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, mut b, mut sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 1.0);
        let id1 = sa.stroke_id(k1).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        // B edits A's stroke.
        let bk1 = b.store.stroke_keys_unordered()[0];
        if let Some(Stroke::ShapeStroke(s)) = b.store.get_stroke_mut(bk1) {
            s.style.set_stroke_width(12.0);
        }
        sync_b_to_a(&b, &mut sb, &mut a, &mut sa, &mut ha)?;

        // A tries to undo its creation -> must skip and keep B's edited stroke.
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::AllSkipped);
        let live_key = a.store.stroke_keys_unordered()[0];
        assert_eq!(sa.stroke_id(live_key), id1);
        assert_eq!(shape_width(&a, live_key), Some(12.0));
        Ok(())
    }

    #[test]
    fn conflict_edit_v0_to_v1_then_remote_v1_to_v2_preserves_v2() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, mut b, mut sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 1.0);
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        // A edits v0 (1.0) -> v1 (4.0)
        if let Some(Stroke::ShapeStroke(s)) = a.store.get_stroke_mut(k1) {
            s.style.set_stroke_width(4.0);
        }
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        // B edits v1 (4.0) -> v2 (16.0)
        let bk1 = b.store.stroke_keys_unordered()[0];
        if let Some(Stroke::ShapeStroke(s)) = b.store.get_stroke_mut(bk1) {
            s.style.set_stroke_width(16.0);
        }
        sync_b_to_a(&b, &mut sb, &mut a, &mut sa, &mut ha)?;

        // A undoes -> v2 preserved!
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::AllSkipped);
        let live_key = a.store.stroke_keys_unordered()[0];
        assert_eq!(shape_width(&a, live_key), Some(16.0));
        Ok(())
    }

    #[test]
    fn create_then_remote_delete_undo_is_noop_and_redo_does_not_resurrect() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, mut b, mut sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 3.0);
        let id1 = sa.stroke_id(k1).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        // B deletes A's stroke.
        let bk1 = b.store.stroke_keys_unordered()[0];
        b.store.set_trashed(bk1, true);
        sync_b_to_a(&b, &mut sb, &mut a, &mut sa, &mut ha)?;
        assert!(a.store.stroke_keys_unordered().is_empty());

        // A undoes -> silent no-op (marks skipped_on_undo = true).
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(a.store.stroke_keys_unordered().is_empty());

        // A redoes -> must NOT resurrect B's deletion!
        let (_, outcome) = ha.redo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(a.store.stroke_keys_unordered().is_empty());
        assert!(sa.live_digest(&a, &id1).is_none());
        Ok(())
    }

    #[test]
    fn delete_then_purge_trashed_then_undo_restores_same_durable_uuid() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 7.0);
        let id1 = sa.stroke_id(k1).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        let _ = sa.changes(&a)?;

        a.store.set_trashed(k1, true);
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        a.purge_trashed_strokes();
        assert!(a.store.keys_unordered().is_empty());

        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        let restored = a.store.stroke_keys_unordered();
        assert_eq!(restored.len(), 1);
        assert_eq!(sa.stroke_id(restored[0]), id1);
        assert_eq!(shape_width(&a, restored[0]), Some(7.0));
        Ok(())
    }

    #[test]
    fn atomic_multi_stroke_group_undo_and_partial_skip() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, mut b, mut sb) = setup_pair()?;

        // Simulate Eraser::Split replacing orig with two new split pieces in a single Record.
        let orig = add_shape(&mut a, 1.0);
        let orig_id = sa.stroke_id(orig).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        a.store.set_trashed(orig, true);
        let p1 = add_shape(&mut a, 2.0);
        let p2 = add_shape(&mut a, 3.0);
        let id_p1 = sa.stroke_id(p1).to_owned();
        let id_p2 = sa.stroke_id(p2).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        sync_a_to_b(&a, &mut sa, &mut b, &mut sb)?;

        // B edits only p2.
        for bk in b.store.stroke_keys_unordered() {
            if sb.stroke_id(bk) == id_p2 {
                if let Some(Stroke::ShapeStroke(s)) = b.store.get_stroke_mut(bk) {
                    s.style.set_stroke_width(99.0);
                }
            }
        }
        sync_b_to_a(&b, &mut sb, &mut a, &mut sa, &mut ha)?;

        // Undo restores orig and removes p1, skips p2 (PartialSkipped(1)).
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::PartialSkipped(1));
        assert!(sa.live_digest(&a, &orig_id).is_some());
        assert!(sa.live_digest(&a, &id_p1).is_none());
        assert!(sa.live_digest(&a, &id_p2).is_some());
        assert_eq!(a.store.stroke_keys_unordered().len(), 2);
        Ok(())
    }

    #[test]
    fn empty_diff_does_not_push_or_clear_redo_stack() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        let _k1 = add_shape(&mut a, 1.0);
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(ha.can_redo());
        assert!(!ha.can_undo());

        // Pending record with no logical change (e.g. Selector::cancel_selection).
        let _ = a.store.record(Instant::now());
        let mode = a.store.take_pending_collab_record().unwrap();
        assert_eq!(mode, PendingCollabRecord::Record);
        assert!(!ha.record_local_changes(&a, &mut sa, mode));
        assert!(ha.can_redo());
        assert!(!ha.can_undo());
        Ok(())
    }

    #[test]
    fn pending_record_is_not_downgraded_by_coalesce() {
        let mut engine = Engine::default();
        let _ = engine.begin_collaboration();
        let _ = engine.store.record(Instant::now());
        let _ = engine.store.update_latest_history_entry(Instant::now());
        assert_eq!(
            engine.store.take_pending_collab_record(),
            Some(PendingCollabRecord::Record)
        );
        assert_eq!(engine.store.take_pending_collab_record(), None);

        let _ = engine.store.update_latest_history_entry(Instant::now());
        assert_eq!(
            engine.store.take_pending_collab_record(),
            Some(PendingCollabRecord::Coalesce)
        );
    }

    #[test]
    fn coalesce_merges_sequential_typing_preserving_original_before() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        let k = add_text(&mut a, "h");
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));

        for text in ["he", "hel", "hell", "hello"] {
            if let Some(Stroke::TextStroke(t)) = a.store.get_stroke_mut(k) {
                t.text = text.to_string();
            }
            assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Coalesce));
        }

        // All typing merged into a single undo entry whose `before` is None.
        assert_eq!(ha.undo_stack.len(), 1);
        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(a.store.stroke_keys_unordered().is_empty());

        let (_, outcome) = ha.redo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        let restored = a.store.stroke_keys_unordered()[0];
        assert_eq!(live_text(&a, restored).as_deref(), Some("hello"));
        Ok(())
    }

    #[test]
    fn coalesce_drops_entry_when_reverted_to_original_before() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        let k = add_text(&mut a, "orig");
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        let _ = sa.changes(&a)?;

        if let Some(Stroke::TextStroke(t)) = a.store.get_stroke_mut(k) {
            t.text = "changed".to_string();
        }
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        assert_eq!(ha.undo_stack.len(), 2);

        if let Some(Stroke::TextStroke(t)) = a.store.get_stroke_mut(k) {
            t.text = "orig".to_string();
        }
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Coalesce));
        assert_eq!(ha.undo_stack.len(), 1);
        Ok(())
    }

    #[test]
    fn chrono_t_only_difference_is_not_a_conflict() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 4.0);
        let id1 = sa.stroke_id(k1).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        let _ = sa.changes(&a)?;

        // Remote bumps chrono_t without changing stroke content.
        let remote_same_content = serde_json::to_value(SharedStroke {
            stroke: (*a.store.get_stroke_arc(k1).unwrap()).clone(),
            layer: StrokeLayer::UserLayer(0),
            chrono_t: Some(500),
        })?;
        let _ = sa.apply_resilient(
            &mut a,
            StrokeChanges {
                upserts: BTreeMap::from([(id1.clone(), remote_same_content)]),
                deletes: vec![],
            },
            false,
        )?;
        ha.sync_checkpoint(&a, &mut sa);

        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(a.store.stroke_keys_unordered().is_empty());
        Ok(())
    }

    #[test]
    fn merge_resync_changes_stroke_keys_but_undo_still_works_by_uuid() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        let k1 = add_shape(&mut a, 2.0);
        let id1 = sa.stroke_id(k1).to_owned();
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        let in_flight = sa.changes(&a)?;
        assert_eq!(in_flight.upserts.len(), 1);

        // Server snapshot contains a remote stroke plus our own stroke later merged.
        let mut remote_engine = Engine::default();
        let _r = add_shape(&mut remote_engine, 8.0);
        let mut remote_state = CollaborationState::default();
        let server_snapshot = remote_state.seed(&remote_engine)?;

        let _ = sa.merge_resync(
            &mut a,
            server_snapshot,
            &in_flight.upserts,
            &in_flight.deletes,
            false,
        )?;
        ha.sync_checkpoint(&a, &mut sa);
        assert_eq!(a.store.stroke_keys_unordered().len(), 2);

        let (_, outcome) = ha.undo(&mut a, &mut sa);
        assert_eq!(outcome, UndoApplyOutcome::Applied);
        assert!(sa.live_digest(&a, &id1).is_none());
        assert_eq!(a.store.stroke_keys_unordered().len(), 1);
        Ok(())
    }

    #[test]
    fn bitmap_byte_budget_trims_oldest_heavy_bitmap_entries() -> anyhow::Result<()> {
        let (mut a, mut sa, mut ha, _b, _sb) = setup_pair()?;

        // Seed 4 unique bitmaps of 64 bytes each (4x4x4) in checkpoint, then delete each one
        // so history exclusively retains their payloads (256 bytes total).
        let mut keys = Vec::new();
        for fill in [1u8, 2, 3, 4] {
            keys.push(a.store.insert_stroke(make_bitmap(4, 4, fill), None));
        }
        ha.sync_checkpoint(&a, &mut sa);
        assert_eq!(ha.total_unique_bitmap_bytes(), 0);

        for k in keys {
            a.store.set_trashed(k, true);
            assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
            a.purge_trashed_strokes();
        }
        assert_eq!(ha.undo_stack.len(), 4);
        assert_eq!(ha.total_unique_bitmap_bytes(), 256);

        // Add a lightweight vector stroke too so we verify it is retained.
        let _s = add_shape(&mut a, 1.0);
        assert!(ha.record_local_changes(&a, &mut sa, PendingCollabRecord::Record));
        assert_eq!(ha.undo_stack.len(), 5);

        // Budget = 140 bytes -> trims oldest 2 bitmap entries, keeping newest 2 (128 B) + vector.
        ha.trim_history_with_budget(MAX_UNDO_LEN, 140);
        assert!(ha.total_unique_bitmap_bytes() <= 140);
        assert_eq!(ha.total_unique_bitmap_bytes(), 128);
        assert_eq!(ha.undo_stack.len(), 3);
        assert!(entry_has_bitmap(&ha.undo_stack[0]));
        assert!(entry_has_bitmap(&ha.undo_stack[1]));
        assert!(!entry_has_bitmap(&ha.undo_stack[2]));
        Ok(())
    }
}
