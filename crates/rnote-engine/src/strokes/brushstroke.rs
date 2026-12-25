// Imports
use super::Content;
use super::content::GeneratedContentImages;
use crate::Drawable;
use crate::Image;
use crate::strokes::content;
use p2d::bounding_volume::{Aabb, BoundingVolume};
use p2d::math::Vector2;
use rnote_compose::Transformable;
use rnote_compose::ext::AabbExt;
use rnote_compose::penpath::{Element, Segment};
use rnote_compose::shapes::Shapeable;
use rnote_compose::style::Composer;
use rnote_compose::{PenPath, Style};
use serde::{Deserialize, Serialize};
use tracing::error;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename = "brushstroke")]
pub struct BrushStroke {
    #[serde(rename = "path")]
    pub path: PenPath,
    #[serde(default, rename = "style")]
    pub style: Style,
    // since the path can have many hitboxes, we store them here and update them when the stroke geometry changes
    #[serde(skip)]
    hitboxes: Vec<Aabb>,
    // cached bounds of `self.path` (without stroke width padding) so `bounds()` is O(1)
    // while remaining valid even if `self.style` is modified externally
    #[serde(skip)]
    path_bounds: Option<Aabb>,
    // cached `(base_seed, advanced_count, advanced_seed)` for `Style::Textured`
    // to avoid O(S^2) repeated seed advancement during incremental rendering
    #[serde(skip)]
    textured_seed_cache: Option<(u64, usize, u64)>,
}

impl Content for BrushStroke {
    fn gen_images(
        &self,
        viewport: Aabb,
        image_scale: f64,
    ) -> Result<GeneratedContentImages, anyhow::Error> {
        /// The threshold of the image size on either axis.
        /// When below it the stroke is rendered as a single image
        const IMAGES_SIZE_THRESHOLD: f64 = 1000.0;
        /// The threshold of the stroke width in relation to either bound axis.
        /// When above it the stroke is rendered as a single image
        const IMAGES_STROKE_WIDTH_BOUNDS_THRESHOLD: f64 = 0.2;
        /// Maximum extent (in pixels at `image_scale`) of a single chunk image when splitting a long stroke
        const CHUNK_SIZE_THRESHOLD: f64 = 512.0;
        /// Maximum extent (in pixels) of a single-image stroke texture on either axis
        const SINGLE_IMAGE_MAX_DIM_PX: f64 = 2048.0;

        let bounds = self.bounds();
        let partial = !viewport.contains(&bounds);
        let Some(bounds) = viewport.intersection(&bounds) else {
            return Ok(GeneratedContentImages::Partial {
                images: vec![],
                viewport,
            });
        };
        let bounds_extents = bounds.extents();

        let image_size_condition = bounds_extents[0] < IMAGES_SIZE_THRESHOLD / image_scale
            && bounds_extents[1] < IMAGES_SIZE_THRESHOLD / image_scale;

        let stroke_width_condition = self.style.stroke_width()
            > IMAGES_STROKE_WIDTH_BOUNDS_THRESHOLD * bounds_extents[0]
            || self.style.stroke_width() > IMAGES_STROKE_WIDTH_BOUNDS_THRESHOLD * bounds_extents[1];

        let stroke_opacity_condition = self.style.stroke_color().is_some_and(|color| color.a < 1.0);

        // if these conditions evaluate true the stroke is rendered as a single image
        let images = if image_size_condition || stroke_width_condition || stroke_opacity_condition {
            // Account for the 1.0 unit loosen applied on each side in `Image::gen_with_cairo`.
            let padded_extents = bounds_extents + Vector2::splat(2.0);
            let max_axis = padded_extents[0].max(padded_extents[1]);
            let effective_scale =
                if max_axis > 0.0 && max_axis * image_scale > SINGLE_IMAGE_MAX_DIM_PX {
                    SINGLE_IMAGE_MAX_DIM_PX / max_axis
                } else {
                    image_scale
                };

            // generate a single image when bounds are smaller than threshold
            match &self.style {
                Style::Smooth(options) => {
                    let image = Image::gen_with_piet(
                        |piet_cx| {
                            self.path.draw_composed(piet_cx, options);
                            Ok(())
                        },
                        bounds,
                        effective_scale,
                    );

                    match image {
                        Ok(image) => vec![image],
                        Err(e) => {
                            error!("Generating images for brushstroke failed , Err: {e:?}");
                            vec![]
                        }
                    }
                }
                Style::Rough(_options) => {
                    // Unsupported
                    vec![]
                }
                Style::Textured(options) => {
                    let image = Image::gen_with_piet(
                        |piet_cx| {
                            self.path.draw_composed(piet_cx, options);
                            Ok(())
                        },
                        bounds,
                        effective_scale,
                    );

                    match image {
                        Ok(image) => vec![image],
                        Err(e) => {
                            error!("Generating images for brushstroke failed , Err: {e:?}");
                            vec![]
                        }
                    }
                }
            }
        } else {
            let max_chunk_extent = CHUNK_SIZE_THRESHOLD / image_scale;

            match &self.style {
                Style::Smooth(options) => {
                    let stroke_padding = options.stroke_width * 0.5;
                    let mut images = Vec::new();
                    let mut chunk_start = self.path.start;
                    let mut chunk_segments: Vec<Segment> = Vec::new();
                    let mut chunk_bounds = Aabb::new_invalid();

                    let flush_chunk = |images: &mut Vec<Image>,
                                       chunk_start: Element,
                                       chunk_segments: &mut Vec<Segment>,
                                       chunk_bounds: Aabb| {
                        if chunk_segments.is_empty() {
                            return;
                        }
                        let segs = std::mem::take(chunk_segments);
                        let Some(render_bounds) = chunk_bounds.intersection(&viewport) else {
                            return;
                        };
                        let chunk_path = PenPath {
                            start: chunk_start,
                            segments: segs,
                        };
                        match Image::gen_with_piet(
                            |piet_cx| {
                                chunk_path.draw_composed(piet_cx, options);
                                Ok(())
                            },
                            render_bounds,
                            image_scale,
                        ) {
                            Ok(image) => images.push(image),
                            Err(e) => {
                                error!("generating images for brushstroke failed , Err: {e:?}");
                            }
                        }
                    };

                    let mut prev = self.path.start;
                    for seg in self.path.segments.iter() {
                        let seg_bounds =
                            PenPath::segment_bounds(prev.pos, seg).loosened(stroke_padding);

                        if !seg_bounds.intersects(&viewport) {
                            flush_chunk(&mut images, chunk_start, &mut chunk_segments, chunk_bounds);
                            chunk_bounds = Aabb::new_invalid();
                            prev = seg.end();
                            continue;
                        }

                        if chunk_segments.is_empty() {
                            chunk_start = prev;
                            chunk_bounds = seg_bounds;
                            chunk_segments.push(*seg);
                        } else {
                            let candidate_bounds = chunk_bounds.merged(&seg_bounds);
                            let candidate_extents = candidate_bounds.extents();
                            if candidate_extents[0] > max_chunk_extent
                                || candidate_extents[1] > max_chunk_extent
                            {
                                flush_chunk(
                                    &mut images,
                                    chunk_start,
                                    &mut chunk_segments,
                                    chunk_bounds,
                                );
                                chunk_start = prev;
                                chunk_bounds = seg_bounds;
                                chunk_segments.push(*seg);
                            } else {
                                chunk_bounds = candidate_bounds;
                                chunk_segments.push(*seg);
                            }
                        }

                        prev = seg.end();
                    }

                    flush_chunk(&mut images, chunk_start, &mut chunk_segments, chunk_bounds);

                    images
                }
                Style::Rough(_) => {
                    // Unsupported
                    vec![]
                }
                Style::Textured(options) => {
                    let stroke_padding = options.stroke_width;
                    let mut current_options = options.clone();
                    let mut chunk_options = options.clone();
                    let mut images = Vec::new();
                    let mut chunk_start = self.path.start;
                    let mut chunk_segments: Vec<Segment> = Vec::new();
                    let mut chunk_bounds = Aabb::new_invalid();

                    let flush_chunk = |images: &mut Vec<Image>,
                                       chunk_start: Element,
                                       chunk_segments: &mut Vec<Segment>,
                                       chunk_bounds: Aabb,
                                       chunk_options: &rnote_compose::style::textured::TexturedOptions| {
                        if chunk_segments.is_empty() {
                            return;
                        }
                        let segs = std::mem::take(chunk_segments);
                        let Some(render_bounds) = chunk_bounds.intersection(&viewport) else {
                            return;
                        };
                        let chunk_path = PenPath {
                            start: chunk_start,
                            segments: segs,
                        };
                        match Image::gen_with_piet(
                            |piet_cx| {
                                chunk_path.draw_composed(piet_cx, chunk_options);
                                Ok(())
                            },
                            render_bounds,
                            image_scale,
                        ) {
                            Ok(image) => images.push(image),
                            Err(e) => {
                                error!("generating images for brushstroke failed , Err: {e:?}");
                            }
                        }
                    };

                    let mut prev = self.path.start;
                    for seg in self.path.segments.iter() {
                        let seg_bounds =
                            PenPath::segment_bounds(prev.pos, seg).loosened(stroke_padding);

                        if !seg_bounds.intersects(&viewport) {
                            flush_chunk(
                                &mut images,
                                chunk_start,
                                &mut chunk_segments,
                                chunk_bounds,
                                &chunk_options,
                            );
                            chunk_bounds = Aabb::new_invalid();
                            current_options.advance_seed();
                            prev = seg.end();
                            continue;
                        }

                        if chunk_segments.is_empty() {
                            chunk_start = prev;
                            chunk_bounds = seg_bounds;
                            chunk_options = current_options.clone();
                            chunk_segments.push(*seg);
                        } else {
                            let candidate_bounds = chunk_bounds.merged(&seg_bounds);
                            let candidate_extents = candidate_bounds.extents();
                            if candidate_extents[0] > max_chunk_extent
                                || candidate_extents[1] > max_chunk_extent
                            {
                                flush_chunk(
                                    &mut images,
                                    chunk_start,
                                    &mut chunk_segments,
                                    chunk_bounds,
                                    &chunk_options,
                                );
                                chunk_start = prev;
                                chunk_bounds = seg_bounds;
                                chunk_options = current_options.clone();
                                chunk_segments.push(*seg);
                            } else {
                                chunk_bounds = candidate_bounds;
                                chunk_segments.push(*seg);
                            }
                        }

                        current_options.advance_seed();
                        prev = seg.end();
                    }

                    flush_chunk(
                        &mut images,
                        chunk_start,
                        &mut chunk_segments,
                        chunk_bounds,
                        &chunk_options,
                    );

                    images
                }
            }
        };

        if partial {
            Ok(GeneratedContentImages::Partial { images, viewport })
        } else {
            Ok(GeneratedContentImages::Full(images))
        }
    }

    fn draw_highlight(
        &self,
        cx: &mut impl piet::RenderContext,
        total_zoom: f64,
    ) -> anyhow::Result<()> {
        const PATH_HIGHLIGHT_MIN_STROKE_WIDTH: f64 = 5.0;
        const DRAW_BOUNDS_THRESHOLD_AREA: f64 = 10_u32.pow(2) as f64;

        let bounds = self.bounds();

        if bounds.scale(total_zoom).volume() < DRAW_BOUNDS_THRESHOLD_AREA {
            cx.fill(bounds.to_kurbo_rect(), &content::CONTENT_HIGHLIGHT_COLOR);
        } else {
            cx.stroke_styled(
                self.outline_path(),
                &content::CONTENT_HIGHLIGHT_COLOR,
                (PATH_HIGHLIGHT_MIN_STROKE_WIDTH / total_zoom)
                    .max(self.style.stroke_width() + 3.0 / total_zoom),
                &piet::StrokeStyle::new()
                    .line_join(piet::LineJoin::Round)
                    .line_cap(piet::LineCap::Round),
            );
        }
        Ok(())
    }

    fn update_geometry(&mut self) {
        self.path_bounds = Some(self.path.bounds());
        self.hitboxes = self.gen_hitboxes_int();
    }
}

impl Drawable for BrushStroke {
    fn draw(&self, cx: &mut impl piet::RenderContext, _image_scale: f64) -> anyhow::Result<()> {
        cx.save().map_err(|e| anyhow::anyhow!("{e:?}"))?;

        match &self.style {
            Style::Smooth(options) => self.path.draw_composed(cx, options),
            Style::Rough(_) => {
                // Rough style currently unsupported for pen paths
                unimplemented!()
            }
            Style::Textured(options) => self.path.draw_composed(cx, options),
        };

        cx.restore().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        Ok(())
    }
}

impl Shapeable for BrushStroke {
    fn bounds(&self) -> Aabb {
        let path_bounds = self.path_bounds.unwrap_or_else(|| self.path.bounds());
        match &self.style {
            Style::Smooth(options) => path_bounds.loosened(options.stroke_width * 0.5),
            Style::Rough(_options) => unimplemented!(),
            Style::Textured(options) => path_bounds.loosened(options.stroke_width),
        }
    }

    fn hitboxes(&self) -> Vec<Aabb> {
        self.hitboxes.clone()
    }

    fn outline_path(&self) -> kurbo::BezPath {
        self.path.outline_path()
    }
}

impl Transformable for BrushStroke {
    fn translate(&mut self, offset: Vector2) {
        self.path.translate(offset);
        if let Some(path_bounds) = &mut self.path_bounds {
            *path_bounds = path_bounds.translate(offset);
        }
    }
    fn rotate(&mut self, angle: f64, center: Vector2) {
        self.path.rotate(angle, center);
        self.path_bounds = Some(self.path.bounds());
    }
    fn scale(&mut self, scale: Vector2) {
        self.path.scale(scale);
        if let Some(path_bounds) = &mut self.path_bounds {
            let mut scaled = path_bounds.scale_non_uniform(scale);
            scaled.ensure_positive();
            *path_bounds = scaled;
        }
        // Using the geometric mean behaves the best when scaling non-uniformly.
        let scale_scalar = (scale[0] * scale[1]).sqrt();
        self.style
            .set_stroke_width(self.style.stroke_width() * scale_scalar);
    }
}

impl BrushStroke {
    pub fn new(start: Element, style: Style) -> Self {
        let path = PenPath::new(start);

        Self::from_penpath(path, style)
    }

    /// Construct from the given pen path and style.
    pub fn from_penpath(path: PenPath, style: Style) -> Self {
        let mut new_brushstroke = Self {
            path,
            style,
            hitboxes: vec![],
            path_bounds: None,
            textured_seed_cache: None,
        };
        new_brushstroke.update_geometry();

        new_brushstroke
    }

    pub fn push_segment(&mut self, segment: Segment) {
        let prev_len = self.path.segments.len();
        self.advance_textured_seed_cache_to(prev_len);

        let prev_pos = self
            .path
            .segments
            .last()
            .map(|s| s.end().pos)
            .unwrap_or(self.path.start.pos);
        if let Some(path_bounds) = &mut self.path_bounds {
            path_bounds.merge(&PenPath::segment_bounds(prev_pos, &segment));
        }
        self.path.segments.push(segment);
    }

    pub fn extend_w_segments(&mut self, segments: impl IntoIterator<Item = Segment>) {
        let prev_len = self.path.segments.len();
        self.advance_textured_seed_cache_to(prev_len);

        if let Some(path_bounds) = &mut self.path_bounds {
            let mut prev_pos = self
                .path
                .segments
                .last()
                .map(|s| s.end().pos)
                .unwrap_or(self.path.start.pos);
            for segment in segments {
                path_bounds.merge(&PenPath::segment_bounds(prev_pos, &segment));
                prev_pos = segment.end().pos;
                self.path.segments.push(segment);
            }
        } else {
            self.path.extend(segments);
        }
    }

    /// Replace the current path with the given new one. the new path must not be empty.
    pub fn replace_path(&mut self, path: PenPath) {
        self.path = path;
        self.textured_seed_cache = None;
        self.update_geometry();
    }

    fn advance_textured_seed_cache_to(&mut self, target_idx: usize) {
        if let Style::Textured(options) = &self.style
            && let Some(base_seed) = options.seed
        {
            let (start_idx, mut seed) = match self.textured_seed_cache {
                Some((cached_base, cached_idx, cached_seed))
                    if cached_base == base_seed && cached_idx <= target_idx =>
                {
                    (cached_idx, cached_seed)
                }
                _ => (0, base_seed),
            };
            for _ in start_idx..target_idx {
                seed = rnote_compose::utils::seed_advance(seed);
            }
            self.textured_seed_cache = Some((base_seed, target_idx, seed));
        } else {
            self.textured_seed_cache = None;
        }
    }

    // internal method generating the current hitboxes.
    fn gen_hitboxes_int(&self) -> Vec<Aabb> {
        let stroke_width = self.style.stroke_width();

        self.path
            .hitboxes()
            .into_iter()
            .map(|hb| hb.loosened(stroke_width * 0.5))
            .collect()
    }

    pub fn gen_image_for_last_segments(
        &self,
        n_last_segments: usize,
        image_scale: f64,
    ) -> Result<Option<Image>, anyhow::Error> {
        let image = match &self.style {
            Style::Smooth(options) => {
                let path_len = self.path.segments.len();
                let target_idx = path_len.saturating_sub(n_last_segments);

                let start_el = target_idx
                    .checked_sub(1)
                    .and_then(|idx| self.path.segments.get(idx))
                    .map(|s| s.end())
                    .unwrap_or(self.path.start);

                let range_path = PenPath::new_w_segments(
                    start_el,
                    self.path.segments[target_idx..].iter().copied(),
                );

                let image = Image::gen_with_piet(
                    |piet_cx| {
                        range_path.draw_composed(piet_cx, options);
                        Ok(())
                    },
                    range_path.composed_bounds(options),
                    image_scale,
                )?;

                Some(image)
            }
            Style::Rough(_) => None,
            Style::Textured(options) => {
                let mut options = options.clone();
                let path_len = self.path.segments.len();
                let target_idx = path_len.saturating_sub(n_last_segments);

                if let Some(base_seed) = options.seed {
                    let (start_idx, mut seed) = match self.textured_seed_cache {
                        Some((cached_base, cached_idx, cached_seed))
                            if cached_base == base_seed && cached_idx <= target_idx =>
                        {
                            (cached_idx, cached_seed)
                        }
                        _ => (0, base_seed),
                    };
                    for _ in start_idx..target_idx {
                        seed = rnote_compose::utils::seed_advance(seed);
                    }
                    options.seed = Some(seed);
                }

                let start_el = target_idx
                    .checked_sub(1)
                    .and_then(|idx| self.path.segments.get(idx))
                    .map(|s| s.end())
                    .unwrap_or(self.path.start);

                let range_path = PenPath::new_w_segments(
                    start_el,
                    self.path.segments[target_idx..].iter().copied(),
                );

                let image = Image::gen_with_piet(
                    |piet_cx| {
                        range_path.draw_composed(piet_cx, &options);
                        Ok(())
                    },
                    range_path.composed_bounds(&options),
                    image_scale,
                )?;

                Some(image)
            }
        };

        Ok(image)
    }
}
