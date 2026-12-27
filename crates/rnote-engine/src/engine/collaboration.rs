//! Stroke-level collaboration. Camera, selection and local tool state are never shared.
use super::Engine;
use crate::WidgetFlags;
use crate::store::{
    HistoryEntry, StrokeKey, chrono_comp::StrokeLayer, render_comp::VIEWPORT_EXTENTS_MARGIN_FACTOR,
};
use crate::strokes::{Content, Stroke};
use p2d::bounding_volume::BoundingVolume;
use rnote_compose::ext::AabbExt;
use rnote_compose::shapes::Shapeable;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

impl Engine {
    pub fn active_brush(&self) -> Option<(StrokeKey, &rnote_compose::Style)> {
        match self.penholder.current_pen_ref() {
            crate::pens::Pen::Brush(brush) => brush.preview(),
            _ => None,
        }
    }
    pub fn begin_collaboration(&mut self) -> WidgetFlags {
        self.collaboration_active = true;
        self.store.history_disabled = true;
        // Release any Arc references held by history so local mutations don't clone the SlotMap.
        self.store.clear_history(HistoryEntry::default())
    }

    pub fn end_collaboration(&mut self) -> WidgetFlags {
        self.collaboration_active = false;
        self.store.history_disabled = false;
        self.store.clear_history(self.store.create_history_entry())
    }

    /// Permanently drop locally trashed strokes during collaboration (undo is disabled).
    pub fn purge_trashed_strokes(&mut self) {
        if self.collaboration_active {
            let _ = self.store.remove_trashed_strokes();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strokes::ShapeStroke;

    fn add(engine: &mut Engine) -> StrokeKey {
        engine
            .store
            .insert_stroke(Stroke::ShapeStroke(ShapeStroke::default()), None)
    }

    #[test]
    fn concurrent_additions_are_merged_without_echo() -> anyhow::Result<()> {
        let mut a = Engine::default();
        let mut b = Engine::default();
        let mut sa = CollaborationState::default();
        let mut sb = CollaborationState::default();
        sa.seed(&a)?;
        sb.seed(&b)?;
        add(&mut a);
        add(&mut b);
        let ca = sa.changes(&a)?;
        let cb = sb.changes(&b)?;
        let _ = sa.apply(&mut a, cb)?;
        let _ = sb.apply(&mut b, ca)?;
        assert_eq!(a.store.stroke_keys_unordered().len(), 2);
        assert_eq!(sa.capture(&a)?, sb.capture(&b)?);
        assert!(sa.changes(&a)?.upserts.is_empty());
        assert!(sb.changes(&b)?.upserts.is_empty());
        Ok(())
    }

    #[test]
    fn deletion_and_late_join() -> anyhow::Result<()> {
        let mut a = Engine::default();
        let key = add(&mut a);
        let mut sa = CollaborationState::default();
        let initial = sa.seed(&a)?;
        let mut b = Engine::default();
        let mut sb = CollaborationState::default();
        let _ = sb.join(&mut b, initial)?;
        a.store.set_trashed(key, true);
        let _ = sb.apply(&mut b, sa.changes(&a)?)?;
        assert!(b.store.stroke_keys_unordered().is_empty());
        assert!(b.store.keys_unordered().is_empty());
        assert!(sb.changes(&b)?.deletes.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_batch_is_atomic() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        add(&mut engine);
        let mut state = CollaborationState::default();
        let before = state.seed(&engine)?;
        let changes = StrokeChanges {
            deletes: before.keys().cloned().collect(),
            upserts: BTreeMap::from([("invalid".into(), serde_json::json!(42))]),
        };
        assert!(state.apply(&mut engine, changes).is_err());
        assert_eq!(state.capture(&engine)?, before);
        Ok(())
    }

    #[test]
    fn edits_during_request_survive_remote_deletion() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        let key = add(&mut engine);
        let mut state = CollaborationState::default();
        let initial = state.seed(&engine)?;
        if let Some(Stroke::ShapeStroke(stroke)) = engine.store.get_stroke_mut(key) {
            stroke.style.set_stroke_width(20.0);
        }
        let _ = state.apply(
            &mut engine,
            StrokeChanges {
                upserts: BTreeMap::new(),
                deletes: initial.keys().cloned().collect(),
            },
        )?;
        assert_eq!(engine.store.stroke_keys_unordered().len(), 1);
        assert_eq!(state.changes(&engine)?.upserts.len(), 1);
        Ok(())
    }

    #[test]
    fn online_undo_cannot_restore_an_old_store() {
        let mut engine = Engine::default();
        add(&mut engine);
        let _ = engine.record(std::time::Instant::now());
        let _ = engine.begin_collaboration();
        assert!(!engine.can_undo());
        let _ = engine.record(std::time::Instant::now());
        assert!(!engine.can_undo());
        let _ = engine.undo(std::time::Instant::now());
        assert_eq!(engine.store.stroke_keys_unordered().len(), 1);
    }

    #[test]
    fn own_echo_does_not_replace_live_stroke() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        let key = add(&mut engine);
        let mut state = CollaborationState::default();
        let changes = state.changes(&engine)?;
        let before = engine.store.get_stroke_arc(key).unwrap();
        let _ = state.apply(&mut engine, changes)?;
        assert!(Arc::ptr_eq(
            &before,
            &engine.store.get_stroke_arc(key).unwrap()
        ));
        Ok(())
    }

    #[test]
    fn reserved_id_matches_upsert_and_is_absent_from_native_file() -> anyhow::Result<()> {
        use crate::fileformats::{FileFormatLoader, rnoteformat::RnoteFile};
        let mut engine = Engine::default();
        let mut state = CollaborationState::default();
        let key = add(&mut engine);
        let id = state.stroke_id(key).to_owned();
        assert!(!state.contains_durable_id(&id));
        let changes = state.changes(&engine)?;
        assert_eq!(changes.upserts.keys().collect::<Vec<_>>(), vec![&id]);
        assert!(state.contains_durable_id(&id));
        let bytes = futures::executor::block_on(engine.save_as_rnote_bytes("test.rnote".into()))??;
        let file = RnoteFile::load_from_bytes(&bytes)?;
        let json = serde_json::to_string(&file.engine_snapshot)?;
        assert!(!json.contains(&id));
        let loaded = futures::executor::block_on(
            crate::engine::EngineSnapshot::load_from_rnote_bytes(bytes),
        )?;
        assert_eq!(loaded.stroke_components.len(), 1);
        Ok(())
    }

    #[test]
    fn empty_apply_is_noop() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        add(&mut engine);
        let mut state = CollaborationState::default();
        let _ = state.seed(&engine)?;
        let flags = state.apply(&mut engine, StrokeChanges::default())?;
        assert!(!flags.redraw);
        assert!(!flags.store_modified);
        Ok(())
    }

    #[test]
    fn purge_trashed_frees_locally_deleted_strokes() {
        let mut engine = Engine::default();
        let _ = engine.begin_collaboration();
        let key = add(&mut engine);
        engine.store.set_trashed(key, true);
        engine.purge_trashed_strokes();
        assert!(engine.store.keys_unordered().is_empty());
    }

    #[test]
    fn selection_and_chrono_bump_do_not_trigger_resends() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        let key = add(&mut engine);
        let mut state = CollaborationState::default();
        let _ = state.seed(&engine)?;

        engine.store.set_selected(key, true);
        engine.store.set_selected(key, false);
        engine.store.update_chrono_to_last(key);

        let changes = state.changes(&engine)?;
        assert!(changes.is_empty());
        Ok(())
    }

    #[test]
    fn apply_resilient_skips_invalid_and_applies_valid() -> anyhow::Result<()> {
        let mut a = Engine::default();
        let key_to_delete = add(&mut a);
        let mut sa = CollaborationState::default();
        let initial = sa.seed(&a)?;
        let delete_id = initial.keys().next().unwrap().clone();

        let mut b = Engine::default();
        let _ = add(&mut b);
        let mut sb = CollaborationState::default();
        let remote = sb.seed(&b)?;
        let (valid_id, valid_value) = remote.into_iter().next().unwrap();

        let changes = StrokeChanges {
            upserts: BTreeMap::from([
                ("corrupt".to_string(), serde_json::json!(42)),
                (valid_id.clone(), valid_value),
            ]),
            deletes: vec![delete_id],
        };

        let (flags, skipped) = sa.apply_resilient(&mut a, changes, false)?;
        assert_eq!(skipped, 1);
        assert!(flags.store_modified);
        assert!(a.store.get_stroke_ref(key_to_delete).is_none());
        assert_eq!(a.store.stroke_keys_unordered().len(), 1);
        assert!(sa.capture(&a)?.contains_key(&valid_id));
        Ok(())
    }

    #[test]
    fn merge_resync_preserves_unsent_and_local_edits() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        let _s0 = add(&mut engine);
        let mut state = CollaborationState::default();
        let base_snapshot = state.seed(&engine)?;

        // In-flight stroke (already passed through `changes()`, then rejected with 409)
        let _s1 = add(&mut engine);
        let in_flight = state.changes(&engine)?;
        assert_eq!(in_flight.upserts.len(), 1);

        // Additional local stroke drawn while the 409 request was in flight
        let _s2 = add(&mut engine);

        // Build a server snapshot with `s0`, a new remote stroke `r1`, and a corrupt entry
        let mut remote_engine = Engine::default();
        let _r1 = add(&mut remote_engine);
        let mut remote_state = CollaborationState::default();
        let mut server_snapshot = base_snapshot;
        server_snapshot.extend(remote_state.seed(&remote_engine)?);
        server_snapshot.insert("corrupt".to_string(), serde_json::json!("bad"));

        let (flags, skipped) = state.merge_resync(
            &mut engine,
            server_snapshot,
            &in_flight.upserts,
            &in_flight.deletes,
            false,
        )?;
        assert_eq!(skipped, 1);
        assert!(flags.store_modified);
        assert_eq!(engine.store.stroke_keys_unordered().len(), 4);

        let follow_up = state.changes(&engine)?;
        assert_eq!(follow_up.upserts.len(), 2);
        assert!(follow_up.deletes.is_empty());
        Ok(())
    }

    #[test]
    fn c1_brushstroke_rough_style_does_not_panic_and_is_rejected() -> anyhow::Result<()> {
        use crate::Drawable;
        use crate::strokes::BrushStroke;
        use p2d::math::Vector2;
        use rnote_compose::Style;
        use rnote_compose::penpath::{Element, PenPath};
        use rnote_compose::style::rough::RoughOptions;

        let path = PenPath::new(Element::new(Vector2::new(10.0, 20.0), 0.5));
        let rough_bs = BrushStroke::from_penpath(path, Style::Rough(RoughOptions::default()));

        // `bounds()` and `draw()` must not panic with `unimplemented!()`.
        let bounds = rough_bs.bounds();
        assert!(bounds.mins[0].is_finite() && bounds.maxs[0].is_finite());
        bounds.assert_valid()?;

        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 32, 32)?;
        let cairo_cx = cairo::Context::new(&surface)?;
        let mut piet_cx = piet_cairo::CairoRenderContext::new(&cairo_cx);
        rough_bs.draw(&mut piet_cx, 1.0)?;

        let rough_shared = serde_json::to_value(SharedStroke {
            stroke: Stroke::BrushStroke(rough_bs),
            layer: StrokeLayer::UserLayer(0),
            chrono_t: Some(1),
        })?;

        // Strict apply must reject it atomically.
        let mut engine = Engine::default();
        let mut state = CollaborationState::default();
        assert!(
            state
                .apply_with_options(
                    &mut engine,
                    StrokeChanges {
                        upserts: BTreeMap::from([("rough-bs".to_string(), rough_shared.clone())]),
                        deletes: vec![],
                    },
                    false,
                )
                .is_err()
        );
        assert!(engine.store.stroke_keys_unordered().is_empty());

        // Resilient apply must skip the rough brushstroke and apply valid sibling strokes.
        let valid_shared = serde_json::to_value(SharedStroke {
            stroke: Stroke::ShapeStroke(ShapeStroke::default()),
            layer: StrokeLayer::UserLayer(0),
            chrono_t: Some(2),
        })?;
        let (flags, skipped) = state.apply_resilient(
            &mut engine,
            StrokeChanges {
                upserts: BTreeMap::from([
                    ("rough-bs".to_string(), rough_shared),
                    ("valid-shape".to_string(), valid_shared),
                ]),
                deletes: vec![],
            },
            false,
        )?;
        assert_eq!(skipped, 1);
        assert!(flags.store_modified);
        assert_eq!(engine.store.stroke_keys_unordered().len(), 1);
        assert!(state.capture(&engine)?.contains_key("valid-shape"));
        Ok(())
    }

    #[test]
    fn c1_chrono_t_u32_max_does_not_overflow_or_break_ordering() -> anyhow::Result<()> {
        // 1. Direct StrokeStore saturation check: setting chrono_t = u32::MAX must not panic on
        //    subsequent insert_stroke or update_chrono_to_last.
        let mut direct_engine = Engine::default();
        let k1 = add(&mut direct_engine);
        direct_engine
            .store
            .set_chrono_layer_and_t(k1, StrokeLayer::UserLayer(0), Some(u32::MAX));
        let k2 = add(&mut direct_engine);
        direct_engine.store.update_chrono_to_last(k1);
        assert_eq!(direct_engine.store.chrono_t(k1), Some(u32::MAX));
        assert_eq!(direct_engine.store.chrono_t(k2), Some(u32::MAX));

        // 2. Collaboration path: remote stroke with chrono_t = u32::MAX is sanitized so local
        //    counter does not overflow or saturate, preserving chronological ordering.
        let mut engine = Engine::default();
        let mut state = CollaborationState::default();
        let remote_max = serde_json::to_value(SharedStroke {
            stroke: Stroke::ShapeStroke(ShapeStroke::default()),
            layer: StrokeLayer::UserLayer(0),
            chrono_t: Some(u32::MAX),
        })?;
        let (flags, skipped) = state.apply_resilient(
            &mut engine,
            StrokeChanges {
                upserts: BTreeMap::from([("max-chrono".to_string(), remote_max)]),
                deletes: vec![],
            },
            false,
        )?;
        assert_eq!(skipped, 0);
        assert!(flags.store_modified);
        assert!(state.changes(&engine)?.is_empty());

        let local_a = add(&mut engine);
        let local_b = add(&mut engine);
        let t_a_before = engine.store.chrono_t(local_a).unwrap();
        let t_b = engine.store.chrono_t(local_b).unwrap();
        assert!(t_a_before < t_b);

        engine.store.update_chrono_to_last(local_a);
        let t_a_after = engine.store.chrono_t(local_a).unwrap();
        assert!(t_a_after > t_b);
        Ok(())
    }

    #[test]
    fn c1_bitmap_image_overflow_dimensions_rejected_and_skipped() -> anyhow::Result<()> {
        use crate::Drawable;
        use crate::Image;
        use crate::image::ImageMemoryFormat;
        use crate::strokes::BitmapImage;
        use rnote_compose::shapes::Rectangle;

        let malicious_bitmap = BitmapImage {
            image: Image {
                data: glib::Bytes::from_owned(Vec::new()),
                rectangle: Rectangle::default(),
                pixel_width: 65536,
                pixel_height: 16384,
                memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
            },
            rectangle: Rectangle::default(),
        };

        assert!(malicious_bitmap.image.assert_valid().is_err());

        // `BitmapImage::draw` must also return Err cleanly instead of panicking.
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 16, 16)?;
        let cairo_cx = cairo::Context::new(&surface)?;
        let mut piet_cx = piet_cairo::CairoRenderContext::new(&cairo_cx);
        assert!(malicious_bitmap.draw(&mut piet_cx, 1.0).is_err());

        let malicious_shared = serde_json::to_value(SharedStroke {
            stroke: Stroke::BitmapImage(malicious_bitmap),
            layer: StrokeLayer::Image,
            chrono_t: Some(1),
        })?;
        let valid_shared = serde_json::to_value(SharedStroke {
            stroke: Stroke::ShapeStroke(ShapeStroke::default()),
            layer: StrokeLayer::UserLayer(0),
            chrono_t: Some(2),
        })?;

        // Strict apply rejects atomically.
        let mut engine = Engine::default();
        let mut state = CollaborationState::default();
        assert!(
            state
                .apply_with_options(
                    &mut engine,
                    StrokeChanges {
                        upserts: BTreeMap::from([(
                            "bad-bitmap".to_string(),
                            malicious_shared.clone(),
                        )]),
                        deletes: vec![],
                    },
                    false,
                )
                .is_err()
        );
        assert!(engine.store.stroke_keys_unordered().is_empty());

        // Resilient apply skips the malicious bitmap without panicking and applies the valid stroke.
        let (flags, skipped) = state.apply_resilient(
            &mut engine,
            StrokeChanges {
                upserts: BTreeMap::from([
                    ("bad-bitmap".to_string(), malicious_shared),
                    ("good-shape".to_string(), valid_shared),
                ]),
                deletes: vec![],
            },
            false,
        )?;
        assert_eq!(skipped, 1);
        assert!(flags.store_modified);
        assert_eq!(engine.store.stroke_keys_unordered().len(), 1);
        assert!(state.capture(&engine)?.contains_key("good-shape"));
        Ok(())
    }

    fn make_bitmap(width: u32, height: u32, fill: u8, tx: f64, ty: f64) -> Stroke {
        use crate::Image;
        use crate::image::ImageMemoryFormat;
        use crate::strokes::BitmapImage;
        use p2d::glamx::DAffine2;
        use p2d::math::Vector2;
        use p2d::shape::Cuboid;
        use rnote_compose::shapes::Rectangle;

        let rect = Rectangle {
            cuboid: Cuboid::new(Vector2::new(width as f64 * 0.5, height as f64 * 0.5)),
            affine: DAffine2::from_translation(Vector2::new(tx, ty)),
        };
        let len = (width as usize) * (height as usize) * 4;
        Stroke::BitmapImage(BitmapImage {
            image: Image {
                data: glib::Bytes::from_owned(vec![fill; len]),
                rectangle: Rectangle {
                    cuboid: Cuboid::new(Vector2::new(width as f64 * 0.5, height as f64 * 0.5)),
                    affine: DAffine2::IDENTITY,
                },
                pixel_width: width,
                pixel_height: height,
                memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
            },
            rectangle: rect,
        })
    }

    #[test]
    fn bitmap_digest_tracks_edits_avoids_resends_and_preserves_echo_identity() -> anyhow::Result<()> {
        use rnote_compose::Transformable;

        let mut engine = Engine::default();
        let key = engine
            .store
            .insert_stroke(make_bitmap(4, 3, 0x7f, 10.123456, -20.987654), None);
        let mut state = CollaborationState::default();

        // Initial change emits the bitmap upsert without retaining its base64 JSON.
        let initial = state.changes(&engine)?;
        assert_eq!(initial.upserts.len(), 1);
        let id = state.stroke_id(key).to_owned();
        assert!(matches!(
            state.baseline.get(&id),
            Some(StrokeDigest::Bitmap(_))
        ));
        assert!(matches!(
            state.cache.get(&key).map(|c| &c.digest),
            Some(StrokeDigest::Bitmap(_))
        ));

        // Identical re-read, selection toggle, and chrono bump must NOT trigger a resend.
        assert!(state.changes(&engine)?.is_empty());
        engine.store.set_selected(key, true);
        engine.store.set_selected(key, false);
        engine.store.update_chrono_to_last(key);
        assert!(state.changes(&engine)?.is_empty());

        // Own echo (with dp3-rounded coordinates) must NOT replace the live Arc<Stroke>.
        let before_arc = engine.store.get_stroke_arc(key).unwrap();
        let _ = state.apply(&mut engine, initial)?;
        assert!(Arc::ptr_eq(
            &before_arc,
            &engine.store.get_stroke_arc(key).unwrap()
        ));
        assert!(state.changes(&engine)?.is_empty());

        // Moving the bitmap triggers an upsert.
        if let Some(Stroke::BitmapImage(bi)) = engine.store.get_stroke_mut(key) {
            bi.translate(p2d::math::Vector2::new(50.0, 25.0));
        }
        let moved = state.changes(&engine)?;
        assert_eq!(moved.upserts.len(), 1);
        assert!(state.changes(&engine)?.is_empty());

        // Modifying a single pixel triggers an upsert.
        if let Some(Stroke::BitmapImage(bi)) = engine.store.get_stroke_mut(key) {
            let mut raw = bi.image.data.to_vec();
            raw[0] ^= 0xff;
            bi.image.data = glib::Bytes::from_owned(raw);
        }
        let pixel_edited = state.changes(&engine)?;
        assert_eq!(pixel_edited.upserts.len(), 1);
        assert!(state.changes(&engine)?.is_empty());

        // export_strokes_by_ids returns live strokes and omits unknown/trashed IDs.
        let exported =
            state.export_strokes_by_ids(&engine, &[id.clone(), "missing-id".to_string()])?;
        assert_eq!(exported.len(), 1);
        assert!(exported.contains_key(&id));
        engine.store.set_trashed(key, true);
        assert!(state.export_strokes_by_ids(&engine, &[id])?.is_empty());
        Ok(())
    }

    #[test]
    fn merge_resync_preserves_unsent_bitmap_edits_and_remote_changes() -> anyhow::Result<()> {
        use rnote_compose::Transformable;

        let mut engine = Engine::default();
        let k_base = engine
            .store
            .insert_stroke(make_bitmap(2, 2, 0x11, 0.0, 0.0), None);
        let mut state = CollaborationState::default();
        let base_snapshot = state.seed(&engine)?;
        let base_id = state.stroke_id(k_base).to_owned();

        // Local unsent edit moving the existing bitmap + a new in-flight bitmap.
        if let Some(Stroke::BitmapImage(bi)) = engine.store.get_stroke_mut(k_base) {
            bi.translate(p2d::math::Vector2::new(15.25, -7.5));
        }
        let in_flight = state.changes(&engine)?;
        assert_eq!(in_flight.upserts.len(), 1);

        // Additional local edit on a second bitmap while the 409 request is in flight.
        let k_local = engine
            .store
            .insert_stroke(make_bitmap(2, 2, 0x22, 40.0, 50.0), None);
        let local_id = state.stroke_id(k_local).to_owned();

        // Remote server snapshot has the original base bitmap plus a new remote bitmap.
        let mut remote_engine = Engine::default();
        let _r = remote_engine
            .store
            .insert_stroke(make_bitmap(2, 2, 0x33, 80.0, 90.0), None);
        let mut remote_state = CollaborationState::default();
        let mut server_snapshot = base_snapshot;
        server_snapshot.extend(remote_state.seed(&remote_engine)?);

        let (flags, skipped) = state.merge_resync(
            &mut engine,
            server_snapshot,
            &in_flight.upserts,
            &in_flight.deletes,
            false,
        )?;
        assert_eq!(skipped, 0);
        assert!(flags.store_modified);
        assert_eq!(engine.store.stroke_keys_unordered().len(), 3);

        // Follow-up changes() must re-send both the moved base bitmap and the new local bitmap,
        // and must NOT echo the untouched remote bitmap.
        let follow_up = state.changes(&engine)?;
        assert_eq!(follow_up.upserts.len(), 2);
        assert!(follow_up.upserts.contains_key(&base_id));
        assert!(follow_up.upserts.contains_key(&local_id));
        assert!(follow_up.deletes.is_empty());

        // Verify the moved bitmap kept its translated transform.
        let merged_base_key = state.ids[&base_id];
        let Some(Stroke::BitmapImage(merged_base)) = engine.store.get_stroke_ref(merged_base_key)
        else {
            panic!("expected BitmapImage");
        };
        assert!((merged_base.rectangle.affine.z_axis[0] - 15.25).abs() < 1e-3);
        assert!((merged_base.rectangle.affine.z_axis[1] - -7.5).abs() < 1e-3);
        Ok(())
    }

    #[test]
    fn bitmap_chrono_t_u32_max_is_sanitized_without_resend() -> anyhow::Result<()> {
        let mut engine = Engine::default();
        let mut state = CollaborationState::default();
        let remote = serde_json::to_value(SharedStrokeRef {
            stroke: &make_bitmap(2, 2, 0xaa, 3.0, 4.0),
            layer: StrokeLayer::Image,
            chrono_t: Some(u32::MAX),
        })?;
        let (flags, skipped) = state.apply_resilient(
            &mut engine,
            StrokeChanges {
                upserts: BTreeMap::from([("bm-max".to_string(), remote)]),
                deletes: vec![],
            },
            false,
        )?;
        assert_eq!(skipped, 0);
        assert!(flags.store_modified);
        assert!(state.changes(&engine)?.is_empty());
        assert!(matches!(
            state.baseline.get("bm-max"),
            Some(StrokeDigest::Bitmap(_))
        ));
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedStroke {
    pub stroke: Stroke,
    pub layer: StrokeLayer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrono_t: Option<u32>,
}

#[derive(Serialize)]
struct SharedStrokeRef<'a> {
    stroke: &'a Stroke,
    layer: StrokeLayer,
    #[serde(skip_serializing_if = "Option::is_none")]
    chrono_t: Option<u32>,
}

/// Serializes only `(stroke, layer)` so `chrono_t` sanitization never forces a re-encode.
#[derive(Serialize)]
struct SharedStrokeNoChronoRef<'a> {
    stroke: &'a Stroke,
    layer: StrokeLayer,
}

fn hash_json_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

fn hash_bytes_dual(bytes: &[u8]) -> (u64, u64) {
    use std::hash::Hasher;
    // Hash 1: std DefaultHasher (SipHash-1-3)
    let mut sip = std::collections::hash_map::DefaultHasher::new();
    sip.write(bytes);
    let h1 = sip.finish();

    // Hash 2: independent 64-bit FNV-1a over 8-byte chunks plus tail and length.
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut h2 = FNV_OFFSET;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for chunk in chunks {
        h2 ^= u64::from_le_bytes(*chunk);
        h2 = h2.wrapping_mul(FNV_PRIME);
    }
    for &b in remainder {
        h2 ^= b as u64;
        h2 = h2.wrapping_mul(FNV_PRIME);
    }
    h2 ^= bytes.len() as u64;
    h2 = h2.wrapping_mul(FNV_PRIME);

    (h1, h2)
}

fn memory_format_tag(fmt: crate::image::ImageMemoryFormat) -> u8 {
    match fmt {
        crate::image::ImageMemoryFormat::R8g8b8a8Premultiplied => 0,
        crate::image::ImageMemoryFormat::B8g8r8a8Premultiplied => 1,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RectBits {
    half_extents: [u64; 2],
    affine: [u64; 6],
}

impl RectBits {
    /// Round to 3 decimal places (matching `rnote_compose::serialize::*_dp3`)
    /// and normalize `-0.0` to `+0.0` so round-tripped echoes compare equal.
    fn dp3_bits(v: f64) -> u64 {
        const SCALE: f64 = 1000.0;
        let rounded = (v * SCALE).round() / SCALE;
        let normalized = if rounded == 0.0 { 0.0 } else { rounded };
        normalized.to_bits()
    }

    fn from_rect(rect: &rnote_compose::shapes::Rectangle) -> Self {
        Self {
            half_extents: [
                Self::dp3_bits(rect.cuboid.half_extents[0]),
                Self::dp3_bits(rect.cuboid.half_extents[1]),
            ],
            affine: [
                Self::dp3_bits(rect.affine.x_axis[0]),
                Self::dp3_bits(rect.affine.x_axis[1]),
                Self::dp3_bits(rect.affine.y_axis[0]),
                Self::dp3_bits(rect.affine.y_axis[1]),
                Self::dp3_bits(rect.affine.z_axis[0]),
                Self::dp3_bits(rect.affine.z_axis[1]),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BitmapDigest {
    pixel_width: u32,
    pixel_height: u32,
    memory_format: u8,
    data_len: usize,
    data_hash_a: u64,
    data_hash_b: u64,
    image_rect: RectBits,
    stroke_rect: RectBits,
    layer: StrokeLayer,
    chrono_t: Option<u32>,
}

impl BitmapDigest {
    fn eq_content(&self, other: &Self) -> bool {
        self.pixel_width == other.pixel_width
            && self.pixel_height == other.pixel_height
            && self.memory_format == other.memory_format
            && self.data_len == other.data_len
            && self.data_hash_a == other.data_hash_a
            && self.data_hash_b == other.data_hash_b
            && self.image_rect == other.image_rect
            && self.stroke_rect == other.stroke_rect
            && self.layer == other.layer
    }

    fn from_bitmap(
        bi: &crate::strokes::BitmapImage,
        layer: StrokeLayer,
        chrono_t: Option<u32>,
    ) -> Self {
        let data = bi.image.data.as_ref();
        let (data_hash_a, data_hash_b) = hash_bytes_dual(data);
        Self {
            pixel_width: bi.image.pixel_width,
            pixel_height: bi.image.pixel_height,
            memory_format: memory_format_tag(bi.image.memory_format),
            data_len: data.len(),
            data_hash_a,
            data_hash_b,
            image_rect: RectBits::from_rect(&bi.image.rectangle),
            stroke_rect: RectBits::from_rect(&bi.rectangle),
            layer,
            chrono_t,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EncodedJson {
    hash: u64,
    json: Arc<String>,
}

impl EncodedJson {
    fn from_string(json: String) -> Self {
        let hash = hash_json_str(&json);
        Self {
            hash,
            json: Arc::new(json),
        }
    }

    fn eq_encoded(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.json, &other.json)
            || (self.hash == other.hash && self.json.as_str() == other.json.as_str())
    }

    fn to_value(&self, chrono_t: Option<u32>) -> anyhow::Result<serde_json::Value> {
        let mut value: serde_json::Value = serde_json::from_str(&self.json)?;
        if let Some(t) = chrono_t
            && let Some(map) = value.as_object_mut()
        {
            map.insert("chrono_t".to_owned(), serde_json::Value::from(t));
        }
        Ok(value)
    }
}

#[derive(Debug, Clone)]
pub(crate) enum StrokeDigest {
    /// Non-image stroke: JSON omits `chrono_t` so sanitizing `chrono_t` never re-encodes.
    Json {
        encoded: EncodedJson,
        chrono_t: Option<u32>,
    },
    /// Bitmap image stroke: compact fingerprint avoiding retained base64 JSON strings.
    Bitmap(BitmapDigest),
}

impl StrokeDigest {
    fn eq_digest(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Json {
                    encoded: a,
                    chrono_t: ta,
                },
                Self::Json {
                    encoded: b,
                    chrono_t: tb,
                },
            ) => ta == tb && a.eq_encoded(b),
            (Self::Bitmap(a), Self::Bitmap(b)) => a == b,
            _ => false,
        }
    }

    pub(crate) fn eq_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Json { encoded: a, .. }, Self::Json { encoded: b, .. }) => a.eq_encoded(b),
            (Self::Bitmap(a), Self::Bitmap(b)) => a.eq_content(b),
            _ => false,
        }
    }

    fn set_chrono_t(&mut self, new_chrono_t: Option<u32>) {
        match self {
            Self::Json { chrono_t, .. } => *chrono_t = new_chrono_t,
            Self::Bitmap(d) => d.chrono_t = new_chrono_t,
        }
    }
}

#[derive(Debug)]
struct CachedStroke {
    /// Retaining a clone of the `Arc<Stroke>` ensures `Arc::make_mut` performs CoW
    /// on any local mutation, so `Arc::ptr_eq` reliably detects unchanged strokes.
    stroke: Arc<Stroke>,
    layer: StrokeLayer,
    chrono_t: Option<u32>,
    digest: StrokeDigest,
}

impl CachedStroke {
    fn to_value(&self) -> anyhow::Result<serde_json::Value> {
        match &self.digest {
            StrokeDigest::Json { encoded, chrono_t } => encoded.to_value(*chrono_t),
            StrokeDigest::Bitmap(_) => {
                CollaborationState::stroke_to_value(&self.stroke, self.layer, self.chrono_t)
            }
        }
    }
}

/// A session-scoped mapping, deliberately not persisted in .rnote files.
#[derive(Debug, Default)]
pub struct CollaborationState {
    keys: HashMap<StrokeKey, String>,
    ids: HashMap<String, StrokeKey>,
    cache: HashMap<StrokeKey, CachedStroke>,
    baseline: BTreeMap<String, StrokeDigest>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StrokeChanges {
    pub upserts: BTreeMap<String, serde_json::Value>,
    pub deletes: Vec<String>,
}

impl StrokeChanges {
    pub fn is_empty(&self) -> bool {
        self.upserts.is_empty() && self.deletes.is_empty()
    }
}

/// Upper bound for remote `chrono_t` values accepted from peers.
/// Values above this threshold are sanitized to `None` so a malicious peer
/// cannot saturate `StrokeStore::chrono_counter` or break local ordering.
const MAX_REMOTE_CHRONO_T: u32 = u32::MAX / 2;

impl CollaborationState {
    fn validate_and_sanitize_shared_stroke(shared: &mut SharedStroke) -> anyhow::Result<()> {
        match &shared.stroke {
            Stroke::BrushStroke(bs) => {
                if matches!(bs.style, rnote_compose::Style::Rough(_)) {
                    anyhow::bail!("BrushStroke with unsupported Rough style");
                }
            }
            Stroke::BitmapImage(bi) => {
                bi.image.assert_valid()?;
            }
            Stroke::ShapeStroke(_) | Stroke::TextStroke(_) | Stroke::VectorImage(_) => {}
        }

        let bounds = shared.stroke.bounds();
        if !bounds.mins[0].is_finite()
            || !bounds.mins[1].is_finite()
            || !bounds.maxs[0].is_finite()
            || !bounds.maxs[1].is_finite()
        {
            anyhow::bail!("Stroke has non-finite bounds: {bounds:?}");
        }
        bounds.assert_valid()?;

        if let Some(t) = shared.chrono_t
            && t > MAX_REMOTE_CHRONO_T
        {
            tracing::warn!(
                "Sanitizing out-of-range remote chrono_t ({t}) to local chrono counter"
            );
            shared.chrono_t = None;
        }

        Ok(())
    }

    fn decode_and_validate_shared_stroke(
        value: serde_json::Value,
    ) -> anyhow::Result<SharedStroke> {
        let mut shared = serde_json::from_value::<SharedStroke>(value)?;
        Self::validate_and_sanitize_shared_stroke(&mut shared)?;
        Ok(shared)
    }

    /// Reserve the same session-local ID for a live preview and its durable upsert.
    pub fn stroke_id(&mut self, key: StrokeKey) -> &str {
        self.keys.entry(key).or_insert_with(|| {
            let id = uuid::Uuid::new_v4().to_string();
            self.ids.insert(id.clone(), key);
            id
        })
    }

    pub fn contains_durable_id(&self, id: &str) -> bool {
        self.baseline.contains_key(id)
    }

    fn stroke_layer(engine: &Engine, key: StrokeKey, stroke: &Stroke) -> StrokeLayer {
        engine
            .store
            .chrono_components
            .get(key)
            .map(|c| c.layer)
            .unwrap_or_else(|| stroke.extract_default_layer())
    }

    fn stroke_to_value(
        stroke: &Stroke,
        layer: StrokeLayer,
        chrono_t: Option<u32>,
    ) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::to_value(SharedStrokeRef {
            stroke,
            layer,
            chrono_t,
        })?)
    }

    fn digest_stroke(
        stroke: &Stroke,
        layer: StrokeLayer,
        chrono_t: Option<u32>,
    ) -> anyhow::Result<StrokeDigest> {
        if let Stroke::BitmapImage(bi) = stroke {
            return Ok(StrokeDigest::Bitmap(BitmapDigest::from_bitmap(
                bi, layer, chrono_t,
            )));
        }
        let json = serde_json::to_string(&SharedStrokeNoChronoRef { stroke, layer })?;
        Ok(StrokeDigest::Json {
            encoded: EncodedJson::from_string(json),
            chrono_t,
        })
    }

    /// Serialize the requested live (non-trashed) strokes by durable collaboration ID.
    /// IDs that are unknown, deleted, trashed, or represent the active unfinished brush are omitted.
    pub fn export_strokes_by_ids(
        &self,
        engine: &Engine,
        ids: &[String],
    ) -> anyhow::Result<BTreeMap<String, serde_json::Value>> {
        let unfinished = engine.active_brush().map(|(key, _)| key);
        let mut out = BTreeMap::new();
        for id in ids {
            let Some(&key) = self.ids.get(id) else {
                continue;
            };
            if Some(key) == unfinished || engine.store.trashed(key) == Some(true) {
                continue;
            }
            let Some(stroke_arc) = engine.store.get_stroke_arc(key) else {
                continue;
            };
            let layer = Self::stroke_layer(engine, key, &stroke_arc);
            let chrono_t = engine.store.chrono_t(key);
            out.insert(
                id.clone(),
                Self::stroke_to_value(&stroke_arc, layer, chrono_t)?,
            );
        }
        Ok(out)
    }

    pub(crate) fn refresh_cache_pub(&mut self, engine: &Engine) -> anyhow::Result<Vec<StrokeKey>> {
        self.refresh_cache(engine)
    }

    /// Returns a snapshot of all logical (non-trashed, non-unfinished-preview) strokes
    /// keyed by their durable collaboration UUID.
    pub(crate) fn snapshot_live(
        &mut self,
        engine: &Engine,
    ) -> anyhow::Result<BTreeMap<String, super::collab_undo::StrokeSnap>> {
        let active = self.refresh_cache(engine)?;
        let mut out = BTreeMap::new();
        for key in active {
            let id = self.keys[&key].clone();
            let cached = &self.cache[&key];
            out.insert(
                id,
                super::collab_undo::StrokeSnap {
                    stroke: Arc::clone(&cached.stroke),
                    layer: cached.layer,
                    chrono_t: cached.chrono_t,
                    digest: cached.digest.clone(),
                },
            );
        }
        Ok(out)
    }

    /// Returns the current logical (non-trashed, non-unfinished-preview) digest for `id`,
    /// reading from the cache refreshed by `refresh_cache_pub`.
    pub(crate) fn live_digest(&self, engine: &Engine, id: &str) -> Option<StrokeDigest> {
        let unfinished = engine.active_brush().map(|(key, _)| key);
        let &key = self.ids.get(id)?;
        if Some(key) == unfinished || engine.store.trashed(key) == Some(true) {
            return None;
        }
        self.cache.get(&key).map(|c| c.digest.clone())
    }

    /// Inserts or replaces a stroke locally using the exact durable collaboration UUID,
    /// without modifying `self.baseline` so the next `changes()` propagates it to the server.
    /// Clears any stale `trashed` flag if restoring a trashed stroke.
    pub fn apply_local_upsert_with_id(
        &mut self,
        engine: &mut Engine,
        id: &str,
        stroke: Arc<Stroke>,
        layer: StrokeLayer,
        chrono_t: Option<u32>,
    ) -> WidgetFlags {
        let existing_key = self.ids.get(id).copied();
        let key = if let Some(key) =
            existing_key.filter(|&key| engine.store.get_stroke_ref(key).is_some())
        {
            *engine.store.get_stroke_mut(key).unwrap() = (*stroke).clone();
            if engine.store.trashed(key) == Some(true) {
                engine.store.set_trashed(key, false);
            }
            engine.store.update_geometry_for_stroke(key);
            engine.store.set_chrono_layer_and_t(key, layer, chrono_t);
            key
        } else {
            let mut owned = (*stroke).clone();
            owned.update_geometry();
            let key = engine.store.insert_stroke(owned, Some(layer));
            if chrono_t.is_some() {
                engine.store.set_chrono_layer_and_t(key, layer, chrono_t);
            }
            if let Some(old_key) = existing_key {
                self.keys.remove(&old_key);
                self.cache.remove(&old_key);
            }
            self.keys.insert(key, id.to_owned());
            self.ids.insert(id.to_owned(), key);
            key
        };

        engine.store.set_rendering_dirty(key);

        let stroke_arc = engine.store.get_stroke_arc(key).unwrap();
        let actual_chrono_t = engine.store.chrono_t(key);
        if let Ok(digest) = Self::digest_stroke(&stroke_arc, layer, actual_chrono_t) {
            self.cache.insert(
                key,
                CachedStroke {
                    stroke: stroke_arc,
                    layer,
                    chrono_t: actual_chrono_t,
                    digest,
                },
            );
        } else {
            self.cache.remove(&key);
        }

        WidgetFlags {
            store_modified: true,
            redraw: true,
            ..WidgetFlags::default()
        }
    }

    /// Removes a stroke locally by durable collaboration UUID without modifying `self.baseline`,
    /// so the next `changes()` emits a delete to the server.
    pub fn apply_local_delete_with_id(&mut self, engine: &mut Engine, id: &str) -> WidgetFlags {
        let Some(key) = self.ids.remove(id) else {
            return WidgetFlags::default();
        };
        self.keys.remove(&key);
        self.cache.remove(&key);
        if engine.store.remove_stroke(key).is_some() {
            WidgetFlags {
                store_modified: true,
                redraw: true,
                ..WidgetFlags::default()
            }
        } else {
            WidgetFlags::default()
        }
    }

    fn refresh_cache(&mut self, engine: &Engine) -> anyhow::Result<Vec<StrokeKey>> {
        let unfinished = engine.active_brush().map(|(key, _)| key);
        let active_keys = engine.store.stroke_keys_unordered();
        let mut active = Vec::with_capacity(active_keys.len());
        let mut live_set = HashSet::with_capacity(active_keys.len());

        for key in active_keys {
            let Some(stroke_arc) = engine.store.get_stroke_arc(key) else {
                continue;
            };
            live_set.insert(key);
            if Some(key) == unfinished {
                // Preserve the reservation, but do not serialize the builder's temporary style.
                continue;
            }
            let layer = Self::stroke_layer(engine, key, &stroke_arc);
            let chrono_t = engine.store.chrono_t(key);
            self.stroke_id(key);

            let cache_hit = self
                .cache
                .get(&key)
                .is_some_and(|c| Arc::ptr_eq(&c.stroke, &stroke_arc) && c.layer == layer);
            if !cache_hit {
                let digest = Self::digest_stroke(&stroke_arc, layer, chrono_t)?;
                self.cache.insert(
                    key,
                    CachedStroke {
                        stroke: stroke_arc,
                        layer,
                        chrono_t,
                        digest,
                    },
                );
            }
            active.push(key);
        }

        // Release cache & mapping entries for strokes that were trashed or removed.
        self.cache.retain(|k, _| live_set.contains(k));
        self.keys.retain(|k, id| {
            if live_set.contains(k) {
                true
            } else {
                self.ids.remove(id);
                false
            }
        });

        Ok(active)
    }

    fn digest_eq(a: Option<&StrokeDigest>, b: Option<&StrokeDigest>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => a.eq_digest(b),
            (None, None) => true,
            _ => false,
        }
    }

    pub fn capture(
        &mut self,
        engine: &Engine,
    ) -> anyhow::Result<BTreeMap<String, serde_json::Value>> {
        let active = self.refresh_cache(engine)?;
        let mut strokes = BTreeMap::new();
        for key in active {
            let id = self.keys[&key].clone();
            strokes.insert(id, self.cache[&key].to_value()?);
        }
        Ok(strokes)
    }

    /// Also records the exact sent state, so later local edits remain detectable.
    pub fn changes(&mut self, engine: &Engine) -> anyhow::Result<StrokeChanges> {
        let active = self.refresh_cache(engine)?;
        let mut upserts = BTreeMap::new();

        for key in active {
            let id = &self.keys[&key];
            let cached = &self.cache[&key];
            let unchanged = self
                .baseline
                .get(id)
                .is_some_and(|base| base.eq_digest(&cached.digest));
            if !unchanged {
                upserts.insert(id.clone(), cached.to_value()?);
                self.baseline.insert(id.clone(), cached.digest.clone());
            }
        }

        let deletes: Vec<String> = self
            .baseline
            .keys()
            .filter(|id| !self.ids.contains_key(*id))
            .cloned()
            .collect();
        for id in &deletes {
            self.baseline.remove(id);
        }

        Ok(StrokeChanges { upserts, deletes })
    }

    pub fn seed(&mut self, engine: &Engine) -> anyhow::Result<BTreeMap<String, serde_json::Value>> {
        let active = self.refresh_cache(engine)?;
        self.baseline.clear();
        let mut result = BTreeMap::new();
        for key in active {
            let id = self.keys[&key].clone();
            let cached = &self.cache[&key];
            result.insert(id.clone(), cached.to_value()?);
            self.baseline.insert(id, cached.digest.clone());
        }
        Ok(result)
    }

    /// A join always uses a new, empty canvas, never overwriting an existing note.
    pub fn join(
        &mut self,
        engine: &mut Engine,
        strokes: BTreeMap<String, serde_json::Value>,
    ) -> anyhow::Result<WidgetFlags> {
        self.join_with_render(engine, strokes, true)
    }

    pub fn join_with_render(
        &mut self,
        engine: &mut Engine,
        strokes: BTreeMap<String, serde_json::Value>,
        render_content: bool,
    ) -> anyhow::Result<WidgetFlags> {
        self.apply_with_options(
            engine,
            StrokeChanges {
                upserts: strokes,
                deletes: vec![],
            },
            render_content,
        )
    }

    /// Reset collaboration state and local store, then reload a fresh snapshot from the server.
    pub fn reset_for_resync(
        &mut self,
        engine: &mut Engine,
        strokes: BTreeMap<String, serde_json::Value>,
        render_content: bool,
    ) -> anyhow::Result<WidgetFlags> {
        self.keys.clear();
        self.ids.clear();
        self.cache.clear();
        self.baseline.clear();

        let mut flags = engine.store.clear();
        flags |= engine.current_pen_update_state();

        if strokes.is_empty() {
            let resize_flags = engine
                .document
                .resize_autoexpand(&engine.store, &engine.camera);
            let doc_resized = resize_flags.resize;
            flags |= resize_flags;
            if render_content && doc_resized {
                flags |= engine.update_background_rendering_current_viewport();
            }
            flags.store_modified = true;
            flags.redraw = render_content;
            return Ok(flags);
        }

        flags |= self.join_with_render(engine, strokes, render_content)?;
        Ok(flags)
    }

    fn render_visible_strokes(engine: &mut Engine, keys_to_render: Vec<StrokeKey>) {
        if keys_to_render.is_empty() {
            return;
        }
        let viewport = engine.camera.viewport();
        let viewport_extended =
            viewport.extend_by(viewport.extents() * VIEWPORT_EXTENTS_MARGIN_FACTOR);
        let visible_keys: Vec<StrokeKey> = keys_to_render
            .into_iter()
            .filter(|&key| {
                engine
                    .store
                    .get_stroke_ref(key)
                    .is_some_and(|s| viewport_extended.intersects(&s.bounds()))
            })
            .collect();
        if !visible_keys.is_empty() {
            engine.store.regenerate_rendering_for_strokes_threaded(
                engine.engine_tasks_tx(),
                &visible_keys,
                viewport,
                engine.camera.image_scale(),
            );
        }
    }

    /// Resync with an authoritative server snapshot (e.g. after HTTP 409) while preserving
    /// both in-flight unsent edits and any newer local edits made in `engine`.
    ///
    /// Corrupt server entries are logged and skipped (counted in the returned `usize`).
    /// Local edits are applied on top of the server snapshot without modifying `self.baseline`,
    /// so the next `changes()` call automatically re-sends them to the server.
    pub fn merge_resync(
        &mut self,
        engine: &mut Engine,
        server_strokes: BTreeMap<String, serde_json::Value>,
        unsent_upserts: &BTreeMap<String, serde_json::Value>,
        unsent_deletes: &[String],
        render_content: bool,
    ) -> anyhow::Result<(WidgetFlags, usize)> {
        // 1. Collect pending local edits from `engine` relative to `self.baseline`,
        //    then merge with caller-supplied in-flight `unsent_upserts` and `unsent_deletes`.
        let active = self.refresh_cache(engine)?;
        let mut pending_upserts: BTreeMap<String, SharedStroke> = BTreeMap::new();

        for key in active {
            let id = &self.keys[&key];
            let cached = &self.cache[&key];
            let unchanged = self
                .baseline
                .get(id)
                .is_some_and(|base| base.eq_digest(&cached.digest));
            if !unchanged {
                pending_upserts.insert(
                    id.clone(),
                    SharedStroke {
                        stroke: (*cached.stroke).clone(),
                        layer: cached.layer,
                        chrono_t: cached.chrono_t,
                    },
                );
            }
        }

        let mut pending_deletes: HashSet<String> = self
            .baseline
            .keys()
            .filter(|id| !self.ids.contains_key(*id))
            .cloned()
            .collect();

        for (id, value) in unsent_upserts {
            if pending_upserts.contains_key(id) || pending_deletes.contains(id) {
                continue;
            }
            match Self::decode_and_validate_shared_stroke(value.clone()) {
                Ok(shared) => {
                    pending_upserts.insert(id.clone(), shared);
                }
                Err(err) => {
                    tracing::warn!(
                        "Skipping invalid unsent local stroke {id} during resync: {err:?}"
                    );
                }
            }
        }

        for id in unsent_deletes {
            if !pending_upserts.contains_key(id) {
                pending_deletes.insert(id.clone());
            }
        }

        // 2. Clear local state and load the server snapshot (`self.baseline` matches server).
        self.keys.clear();
        self.ids.clear();
        self.cache.clear();
        self.baseline.clear();

        let mut flags = engine.store.clear();
        flags |= engine.current_pen_update_state();

        let (server_flags, skipped_invalid) = self.apply_internal(
            engine,
            StrokeChanges {
                upserts: server_strokes,
                deletes: vec![],
            },
            render_content,
            true,
        )?;
        flags |= server_flags;

        // 3. Re-apply preserved local edits on top of the server snapshot without touching
        //    `self.baseline` so `changes()` will emit them on the next sync cycle.
        let mut local_changed = false;
        let mut local_keys_to_render = Vec::with_capacity(pending_upserts.len());

        for id in pending_deletes {
            if let Some(key) = self.ids.remove(&id) {
                engine.store.remove_stroke(key);
                self.keys.remove(&key);
                self.cache.remove(&key);
                local_changed = true;
            }
        }

        for (id, mut shared) in pending_upserts {
            let mut incoming_digest =
                Self::digest_stroke(&shared.stroke, shared.layer, shared.chrono_t)?;
            let existing_key = self.ids.get(&id).copied();
            if let Some(key) = existing_key
                && self
                    .cache
                    .get(&key)
                    .is_some_and(|c| c.digest.eq_digest(&incoming_digest))
            {
                continue;
            }

            let key = if let Some(key) =
                existing_key.filter(|&key| engine.store.get_stroke_ref(key).is_some())
            {
                *engine.store.get_stroke_mut(key).unwrap() = shared.stroke;
                if engine.store.trashed(key) == Some(true) {
                    engine.store.set_trashed(key, false);
                }
                engine.store.update_geometry_for_stroke(key);
                engine
                    .store
                    .set_chrono_layer_and_t(key, shared.layer, shared.chrono_t);
                key
            } else {
                shared.stroke.update_geometry();
                let key = engine
                    .store
                    .insert_stroke(shared.stroke, Some(shared.layer));
                if shared.chrono_t.is_some() {
                    engine
                        .store
                        .set_chrono_layer_and_t(key, shared.layer, shared.chrono_t);
                }
                self.keys.insert(key, id.clone());
                self.ids.insert(id, key);
                key
            };

            let stroke_arc = engine.store.get_stroke_arc(key).unwrap();
            let actual_chrono_t = engine.store.chrono_t(key);
            incoming_digest.set_chrono_t(actual_chrono_t);
            self.cache.insert(
                key,
                CachedStroke {
                    stroke: stroke_arc,
                    layer: shared.layer,
                    chrono_t: actual_chrono_t,
                    digest: incoming_digest,
                },
            );
            local_keys_to_render.push(key);
            local_changed = true;
        }

        if local_changed {
            if !engine.store.history_disabled {
                flags |= engine
                    .store
                    .clear_history(engine.store.create_history_entry());
            }
            flags |= engine.current_pen_update_state();
            let resize_flags = engine
                .document
                .resize_autoexpand(&engine.store, &engine.camera);
            let doc_resized = resize_flags.resize;
            flags |= resize_flags;
            if render_content && doc_resized {
                flags |= engine.update_background_rendering_current_viewport();
            }
            if render_content {
                Self::render_visible_strokes(engine, local_keys_to_render);
            }
            flags.store_modified = true;
            flags.redraw = render_content;
        } else if !flags.store_modified {
            let resize_flags = engine
                .document
                .resize_autoexpand(&engine.store, &engine.camera);
            let doc_resized = resize_flags.resize;
            flags |= resize_flags;
            if render_content && doc_resized {
                flags |= engine.update_background_rendering_current_viewport();
            }
            flags.store_modified = true;
            flags.redraw = render_content;
        }

        Ok((flags, skipped_invalid))
    }

    pub fn apply(
        &mut self,
        engine: &mut Engine,
        changes: StrokeChanges,
    ) -> anyhow::Result<WidgetFlags> {
        self.apply_with_options(engine, changes, true)
    }

    pub fn apply_with_options(
        &mut self,
        engine: &mut Engine,
        changes: StrokeChanges,
        render_content: bool,
    ) -> anyhow::Result<WidgetFlags> {
        let (flags, _) = self.apply_internal(engine, changes, render_content, false)?;
        Ok(flags)
    }

    /// Apply remote changes resiliently: invalid remote strokes are logged and skipped
    /// instead of aborting the entire batch. Returns `(flags, skipped_invalid)`.
    pub fn apply_resilient(
        &mut self,
        engine: &mut Engine,
        changes: StrokeChanges,
        render_content: bool,
    ) -> anyhow::Result<(WidgetFlags, usize)> {
        self.apply_internal(engine, changes, render_content, true)
    }

    fn apply_internal(
        &mut self,
        engine: &mut Engine,
        changes: StrokeChanges,
        render_content: bool,
        skip_invalid: bool,
    ) -> anyhow::Result<(WidgetFlags, usize)> {
        if changes.is_empty() {
            return Ok((WidgetFlags::default(), 0));
        }

        // Validate/decode the batch before touching engine state.
        let mut decoded = Vec::with_capacity(changes.upserts.len());
        let mut skipped_invalid = 0usize;
        for (id, value) in changes.upserts {
            match Self::decode_and_validate_shared_stroke(value) {
                Ok(shared) => decoded.push((id, shared)),
                Err(err) if skip_invalid => {
                    tracing::warn!("Skipping invalid remote stroke {id}: {err:?}");
                    skipped_invalid += 1;
                }
                Err(err) => return Err(err),
            }
        }

        if decoded.is_empty() && changes.deletes.is_empty() {
            return Ok((WidgetFlags::default(), skipped_invalid));
        }

        if !(self.keys.is_empty() && engine.store.stroke_keys_unordered().is_empty()) {
            let _ = self.refresh_cache(engine)?;
        }

        let mut changed = false;
        let mut existing_mutated = false;
        let mut keys_to_render = Vec::with_capacity(decoded.len());

        for id in changes.deletes {
            let existing_key = self.ids.get(&id).copied();
            let current = existing_key
                .and_then(|k| self.cache.get(&k))
                .map(|c| &c.digest);
            // Keep edits made locally while the network request was in flight;
            // the next exchange sends them as a new, later operation.
            if Self::digest_eq(current, self.baseline.get(&id)) {
                if let Some(key) = existing_key {
                    engine.store.remove_stroke(key);
                    self.keys.remove(&key);
                    self.cache.remove(&key);
                    self.ids.remove(&id);
                    changed = true;
                    existing_mutated = true;
                }
            }
            self.baseline.remove(&id);
        }

        for (id, mut shared) in decoded {
            let mut incoming_digest =
                Self::digest_stroke(&shared.stroke, shared.layer, shared.chrono_t)?;
            let existing_key = self.ids.get(&id).copied();
            let current = existing_key
                .and_then(|k| self.cache.get(&k))
                .map(|c| &c.digest);

            if current.is_some_and(|c| c.eq_digest(&incoming_digest)) {
                self.baseline.insert(id, current.unwrap().clone());
                continue;
            }
            if !Self::digest_eq(current, self.baseline.get(&id)) {
                self.baseline.insert(id, incoming_digest);
                continue;
            }

            let key = if let Some(key) =
                existing_key.filter(|&key| engine.store.get_stroke_ref(key).is_some())
            {
                *engine.store.get_stroke_mut(key).unwrap() = shared.stroke;
                if engine.store.trashed(key) == Some(true) {
                    engine.store.set_trashed(key, false);
                }
                engine.store.update_geometry_for_stroke(key);
                engine
                    .store
                    .set_chrono_layer_and_t(key, shared.layer, shared.chrono_t);
                existing_mutated = true;
                key
            } else {
                // Compute hitboxes before inserting so R-tree insertion is O(log N)
                // without an extra linear update_with_key scan.
                shared.stroke.update_geometry();
                let key = engine
                    .store
                    .insert_stroke(shared.stroke, Some(shared.layer));
                if shared.chrono_t.is_some() {
                    engine
                        .store
                        .set_chrono_layer_and_t(key, shared.layer, shared.chrono_t);
                }
                self.keys.insert(key, id.clone());
                self.ids.insert(id.clone(), key);
                key
            };

            let stroke_arc = engine.store.get_stroke_arc(key).unwrap();
            let actual_chrono_t = engine.store.chrono_t(key);
            incoming_digest.set_chrono_t(actual_chrono_t);
            self.cache.insert(
                key,
                CachedStroke {
                    stroke: stroke_arc,
                    layer: shared.layer,
                    chrono_t: actual_chrono_t,
                    digest: incoming_digest.clone(),
                },
            );
            self.baseline.insert(id, incoming_digest);
            keys_to_render.push(key);
            changed = true;
        }

        if !changed {
            return Ok((WidgetFlags::default(), skipped_invalid));
        }

        let mut flags = WidgetFlags::default();
        if !engine.store.history_disabled {
            // Keep history bounded if apply() is called without begin_collaboration().
            flags |= engine
                .store
                .clear_history(engine.store.create_history_entry());
        }
        // Only update pen state when an existing stroke was deleted or modified so
        // new remote strokes never interrupt Selector or trigger Typewriter UI refreshes.
        if existing_mutated {
            flags |= engine.current_pen_update_state();
        }
        let resize_flags = engine
            .document
            .resize_autoexpand(&engine.store, &engine.camera);
        let doc_resized = resize_flags.resize;
        flags |= resize_flags;
        if render_content && doc_resized {
            flags |= engine.update_background_rendering_current_viewport();
        }

        if render_content {
            Self::render_visible_strokes(engine, keys_to_render);
        }

        flags.store_modified = true;
        flags.redraw = render_content;
        Ok((flags, skipped_invalid))
    }
}
