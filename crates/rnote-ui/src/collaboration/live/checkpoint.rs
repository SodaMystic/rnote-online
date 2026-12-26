use super::super::ws_proto::{
    DeltaEncoder, encode_ink_begin, encode_pressure,
};
use super::{Event, Point, StrokeKey};

const MIN_WIRE_STEP_DOC_UNITS: f64 = 0.5;

/// A bounded, uniformly sampled copy of the active path, independent of durable serialization.
/// `last` is kept separately so the replacement always ends at the most recent sample.
#[derive(Debug)]
pub(super) struct ActiveBrush {
    pub(super) key: StrokeKey,
    pub(super) id: String,
    width: f64,
    color: String,
    rgba: [u8; 4],
    flags: u8,
    samples: Vec<Point>,
    stride: usize,
    count: usize,
    last: Point,
    last_wire: Point,
    delta_enc: DeltaEncoder,
}

impl ActiveBrush {
    const CAPACITY: usize = 128;

    pub(super) fn new(
        key: StrokeKey,
        id: String,
        width: f64,
        color: String,
        rgba: [u8; 4],
        flags: u8,
        first: Point,
    ) -> Self {
        let delta_enc = DeltaEncoder::new(id.clone(), first[0], first[1]);
        Self {
            key,
            id,
            width,
            color,
            rgba,
            flags,
            samples: vec![first],
            stride: 1,
            count: 1,
            last: first,
            last_wire: first,
            delta_enc,
        }
    }

    pub(super) fn record(&mut self, point: Point) -> bool {
        if point == self.last {
            return false;
        }
        if self.count.is_multiple_of(self.stride) {
            if self.samples.len() == Self::CAPACITY {
                self.samples = self.samples.iter().step_by(2).copied().collect();
                self.stride *= 2;
            }
            self.samples.push(point);
        }
        self.count += 1;
        self.last = point;
        true
    }

    /// Record a point for WebSocket binary streaming with `< 0.5` doc-unit micro-move filtering
    /// (unless `force` is set, e.g. on stroke release).
    pub(super) fn record_ws(
        &mut self,
        point: Point,
        force: bool,
        out_frames: &mut Vec<Vec<u8>>,
    ) -> bool {
        let recorded = self.record(point);
        if !recorded && !force {
            return false;
        }
        let dist = (point[0] - self.last_wire[0]).hypot(point[1] - self.last_wire[1]);
        if !force && dist < MIN_WIRE_STEP_DOC_UNITS {
            return false;
        }
        if force && point == self.last_wire {
            return false;
        }
        self.last_wire = point;
        self.delta_enc.push(point[0], point[1], point[2], out_frames);
        true
    }

    pub(super) fn flush_ws(&mut self, out_frames: &mut Vec<Vec<u8>>) {
        self.delta_enc.flush(out_frames);
    }

    pub(super) fn ws_begin_frame(&self) -> Option<Vec<u8>> {
        let [x, y, p] = self.samples[0];
        encode_ink_begin(
            self.flags,
            &self.id,
            x,
            y,
            encode_pressure(p),
            self.width as f32,
            self.rgba,
        )
        .ok()
    }

    /// Re-emit the active stroke from scratch after a WebSocket reconnect.
    pub(super) fn ws_checkpoint_frames(&self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let Some(begin) = self.ws_begin_frame() else {
            return frames;
        };
        frames.push(begin);
        let [x0, y0, _] = self.samples[0];
        let mut enc = DeltaEncoder::new(self.id.clone(), x0, y0);
        for &[x, y, p] in &self.samples[1..] {
            enc.push(x, y, p, &mut frames);
        }
        if !(self.count - 1).is_multiple_of(self.stride) {
            let [lx, ly, lp] = self.last;
            enc.push(lx, ly, lp, &mut frames);
        }
        enc.flush(&mut frames);
        frames
    }

    pub(super) fn checkpoint(&self, events: &mut Vec<Event>) {
        let [x, y, p] = self.samples[0];
        events.push(Event::Begin {
            id: self.id.clone(),
            x,
            y,
            p,
            width: self.width,
            color: self.color.clone(),
        });
        let mut points = self.samples[1..].to_vec();
        if !(self.count - 1).is_multiple_of(self.stride) {
            points.push(self.last);
        }
        if !points.is_empty() {
            events.push(Event::Append {
                id: self.id.clone(),
                points,
            });
        }
    }
}
