//! Lossless compact wire encoding for `brushstroke` paths in online rooms.
//!
//! Replaces verbose `{"lineto":{"end":{"pos":[x,y],"pressure":p}}}` segment arrays
//! with delta-encoded `×1000` integer triples `[x0, y0, p0, dx1, dy1, dp1, ...]`
//! under `path.lineto_d1000`. Matches Rnote's existing 3-decimal (`dp3`) JSON precision
//! with zero dropped points and ~6× smaller payloads. `.rnote` files and `rnote-engine`
//! structs remain completely untouched.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const SCALE: f64 = 1000.0;
const MAX_COORD_D1000: i64 = 1_000_000_000_000; // ±1e9 doc units
const MAX_PRESSURE_D1000: i64 = 1_000_000; // ±1e3
const MAX_COMPACT_INTS: usize = 300_000; // up to 100,000 points per stroke

fn brushstroke_path_ref(value: &Value) -> Option<&Map<String, Value>> {
    value
        .get("stroke")
        .and_then(|s| s.get("brushstroke"))
        .and_then(|b| b.get("path"))
        .and_then(Value::as_object)
}

fn brushstroke_path_mut(value: &mut Value) -> Option<&mut Map<String, Value>> {
    value
        .get_mut("stroke")
        .and_then(|s| s.get_mut("brushstroke"))
        .and_then(|b| b.get_mut("path"))
        .and_then(Value::as_object_mut)
}

pub(crate) fn has_compact_path(value: &Value) -> bool {
    brushstroke_path_ref(value).is_some_and(|p| p.contains_key("lineto_d1000"))
}

pub(crate) fn has_expandable_segments(value: &Value) -> bool {
    brushstroke_path_ref(value)
        .and_then(|p| p.get("segments"))
        .and_then(Value::as_array)
        .is_some_and(|segs| !segs.is_empty())
}

fn quantize(value: f64, limit: i64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let scaled = (value * SCALE).round();
    if !scaled.is_finite() || scaled.abs() > limit as f64 {
        return None;
    }
    Some(scaled as i64)
}

/// Convert a single `brushstroke` stroke's `path.segments` to `path.lineto_d1000`
/// if and only if every segment is a valid finite `lineto` within safe integer bounds.
/// Otherwise leaves `value` untouched.
pub(crate) fn compact_brushstroke_value(value: &mut Value) {
    let encoded = {
        let Some(path) = brushstroke_path_ref(value) else {
            return;
        };
        if path.contains_key("lineto_d1000") {
            return;
        }
        let Some(segments) = path.get("segments").and_then(Value::as_array) else {
            return;
        };
        if segments.is_empty() || segments.len().saturating_mul(3) > MAX_COMPACT_INTS {
            return;
        }
        let mut out: Vec<Value> = Vec::with_capacity(segments.len() * 3);
        let mut prev: Option<(i64, i64, i64)> = None;
        for seg in segments {
            let Some(end) = seg
                .as_object()
                .filter(|m| m.len() == 1)
                .and_then(|m| m.get("lineto"))
                .and_then(|l| l.as_object())
                .filter(|m| m.len() == 1)
                .and_then(|m| m.get("end"))
                .and_then(Value::as_object)
            else {
                return;
            };
            let Some(pos) = end.get("pos").and_then(Value::as_array) else {
                return;
            };
            if pos.len() != 2 {
                return;
            }
            let (Some(xf), Some(yf), Some(pf)) = (
                pos[0].as_f64(),
                pos[1].as_f64(),
                end.get("pressure").and_then(Value::as_f64),
            ) else {
                return;
            };
            let (Some(x), Some(y), Some(p)) = (
                quantize(xf, MAX_COORD_D1000),
                quantize(yf, MAX_COORD_D1000),
                quantize(pf, MAX_PRESSURE_D1000),
            ) else {
                return;
            };
            match prev {
                None => {
                    out.push(Value::from(x));
                    out.push(Value::from(y));
                    out.push(Value::from(p));
                }
                Some((px, py, pp)) => {
                    let (Some(dx), Some(dy), Some(dp)) =
                        (x.checked_sub(px), y.checked_sub(py), p.checked_sub(pp))
                    else {
                        return;
                    };
                    out.push(Value::from(dx));
                    out.push(Value::from(dy));
                    out.push(Value::from(dp));
                }
            }
            prev = Some((x, y, p));
        }
        out
    };

    if let Some(path) = brushstroke_path_mut(value) {
        path.remove("segments");
        path.insert("lineto_d1000".to_owned(), Value::Array(encoded));
    }
}

/// Expand a single `brushstroke` stroke's `path.lineto_d1000` back into `path.segments`.
pub(crate) fn expand_brushstroke_value(value: &mut Value) -> Result<()> {
    let segments = {
        let Some(path) = brushstroke_path_ref(value) else {
            return Ok(());
        };
        if !path.contains_key("lineto_d1000") {
            return Ok(());
        }
        if path.contains_key("segments") {
            bail!("brushstroke path cannot contain both segments and lineto_d1000");
        }
        let arr = path
            .get("lineto_d1000")
            .and_then(Value::as_array)
            .context("lineto_d1000 must be an array")?;
        if arr.is_empty() || arr.len() > MAX_COMPACT_INTS || arr.len() % 3 != 0 {
            bail!("invalid lineto_d1000 length: {}", arr.len());
        }

        let mut out: Vec<Value> = Vec::with_capacity(arr.len() / 3);
        let mut cur: Option<(i64, i64, i64)> = None;
        for chunk in arr.chunks_exact(3) {
            let a = chunk[0]
                .as_i64()
                .context("lineto_d1000 x must be an integer")?;
            let b = chunk[1]
                .as_i64()
                .context("lineto_d1000 y must be an integer")?;
            let c = chunk[2]
                .as_i64()
                .context("lineto_d1000 pressure must be an integer")?;
            let (x, y, p) = match cur {
                None => (a, b, c),
                Some((px, py, pp)) => (
                    px.checked_add(a).context("lineto_d1000 x overflow")?,
                    py.checked_add(b).context("lineto_d1000 y overflow")?,
                    pp.checked_add(c).context("lineto_d1000 pressure overflow")?,
                ),
            };
            if x.abs() > MAX_COORD_D1000 || y.abs() > MAX_COORD_D1000 || p.abs() > MAX_PRESSURE_D1000
            {
                bail!("lineto_d1000 value out of range: ({x}, {y}, {p})");
            }
            cur = Some((x, y, p));
            out.push(json!({
                "lineto": {
                    "end": {
                        "pos": [x as f64 / SCALE, y as f64 / SCALE],
                        "pressure": p as f64 / SCALE,
                    }
                }
            }));
        }
        out
    };

    if let Some(path) = brushstroke_path_mut(value) {
        path.remove("lineto_d1000");
        path.insert("segments".to_owned(), Value::Array(segments));
    }
    Ok(())
}

pub(crate) fn compact_upserts(map: &mut BTreeMap<String, Value>) {
    for value in map.values_mut() {
        compact_brushstroke_value(value);
    }
}

/// Expand all compact `lineto_d1000` brushstrokes in place, dropping any malformed entries.
/// Returns the number of skipped malformed strokes.
pub(crate) fn expand_upserts(map: &mut BTreeMap<String, Value>) -> usize {
    let mut bad_ids = Vec::new();
    for (id, value) in map.iter_mut() {
        if has_compact_path(value)
            && let Err(err) = expand_brushstroke_value(value)
        {
            tracing::warn!(%id, error = %err, "Skipping malformed compact brushstroke");
            bad_ids.push(id.clone());
        }
    }
    let skipped = bad_ids.len();
    for id in bad_ids {
        map.remove(&id);
    }
    skipped
}

pub(crate) async fn expand_upserts_async(
    mut map: BTreeMap<String, Value>,
) -> (BTreeMap<String, Value>, usize) {
    if !map.values().any(has_compact_path) {
        return (map, 0);
    }
    blocking::unblock(move || {
        let skipped = expand_upserts(&mut map);
        (map, skipped)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_brushstroke() -> Value {
        json!({
            "stroke": {
                "brushstroke": {
                    "path": {
                        "start": { "pos": [-1594.923, 2058.428], "pressure": 0.554 },
                        "segments": [
                            { "lineto": { "end": { "pos": [-1594.923, 2058.428], "pressure": 0.554 } } },
                            { "lineto": { "end": { "pos": [-1594.950, 2058.528], "pressure": 0.553 } } },
                            { "lineto": { "end": { "pos": [-1594.800, 2058.700], "pressure": 0.600 } } }
                        ]
                    },
                    "style": { "smooth": { "stroke_width": 1.5 } }
                }
            },
            "layer": "user_layer",
            "chrono_t": 42
        })
    }

    #[test]
    fn roundtrip_is_bit_exact_and_much_smaller() {
        let original = sample_brushstroke();
        let orig_len = serde_json::to_vec(&original).unwrap().len();
        let mut compacted = original.clone();
        compact_brushstroke_value(&mut compacted);
        assert!(has_compact_path(&compacted));
        assert!(!has_expandable_segments(&compacted));
        let compact_len = serde_json::to_vec(&compacted).unwrap().len();
        assert!(compact_len < orig_len, "expected {compact_len} < {orig_len}");
        assert_eq!(
            compacted["stroke"]["brushstroke"]["path"]["lineto_d1000"],
            json!([-1594923, 2058428, 554, -27, 100, -1, 150, 172, 47])
        );

        expand_brushstroke_value(&mut compacted).unwrap();
        assert!(!has_compact_path(&compacted));
        assert_eq!(compacted, original);
    }

    #[test]
    fn leaves_mixed_segment_types_untouched() {
        let mixed = json!({
            "stroke": {
                "brushstroke": {
                    "path": {
                        "start": { "pos": [0.0, 0.0], "pressure": 0.5 },
                        "segments": [
                            { "lineto": { "end": { "pos": [1.0, 2.0], "pressure": 0.5 } } },
                            { "quadbezto": { "cp": [2.0, 3.0], "end": { "pos": [4.0, 5.0], "pressure": 0.5 } } }
                        ]
                    }
                }
            },
            "layer": "user_layer"
        });
        let mut out = mixed.clone();
        compact_brushstroke_value(&mut out);
        assert!(!has_compact_path(&out));
        assert_eq!(out, mixed);
    }

    #[test]
    fn expand_rejects_malformed_compact_payloads() {
        let mut bad_len = json!({
            "stroke": { "brushstroke": { "path": { "lineto_d1000": [1, 2] } } },
            "layer": "user_layer"
        });
        assert!(expand_brushstroke_value(&mut bad_len).is_err());

        let mut both = json!({
            "stroke": { "brushstroke": { "path": { "segments": [], "lineto_d1000": [0, 0, 500] } } },
            "layer": "user_layer"
        });
        assert!(expand_brushstroke_value(&mut both).is_err());

        let mut float_val = json!({
            "stroke": { "brushstroke": { "path": { "lineto_d1000": [0.5, 0, 500] } } },
            "layer": "user_layer"
        });
        assert!(expand_brushstroke_value(&mut float_val).is_err());

        let mut overflow = json!({
            "stroke": { "brushstroke": { "path": { "lineto_d1000": [MAX_COORD_D1000, 0, 500, 1, 0, 0] } } },
            "layer": "user_layer"
        });
        assert!(expand_brushstroke_value(&mut overflow).is_err());
    }
}
