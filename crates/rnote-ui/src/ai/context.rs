use anyhow::{Context, anyhow};
use rnote_compose::SplitOrder;
use rnote_engine::Engine;
use rnote_engine::engine::StrokeContent;
use rnote_engine::strokes::Stroke;
use std::io::Cursor;

pub(crate) const MAX_DOC_PAGE_PNG_PX: u32 = 1600;
pub(crate) const MAX_DOC_PAGES: usize = 6;

const DEFAULT_BITMAP_SCALEFACTOR: f64 = 1.8;
const MIN_BITMAP_SCALEFACTOR: f64 = 0.05;
const DOC_PAGE_MARGIN: f64 = 0.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ContextMode {
    #[default]
    None,
    Document,
}

impl ContextMode {
    pub(crate) fn as_wire(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Document => "document",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ExportedContext {
    pub png_images: Vec<Vec<u8>>,
    pub extracted_text: Option<String>,
}

fn collect_text_strokes(content: &StrokeContent) -> Option<String> {
    let mut parts = Vec::new();
    for layered in &content.strokes {
        if let Stroke::TextStroke(text_stroke) = layered.stroke.as_ref() {
            let trimmed = text_stroke.text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_owned());
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn compute_render_scale(content: &StrokeContent, margin: f64, max_px: u32) -> f64 {
    let Some(bounds) = content.bounds() else {
        return DEFAULT_BITMAP_SCALEFACTOR;
    };
    let extents = bounds.extents();
    let width = (extents[0] + margin * 2.0).max(1.0);
    let height = (extents[1] + margin * 2.0).max(1.0);
    let max_dim = width.max(height);
    let cap_scale = (max_px as f64) / max_dim;
    DEFAULT_BITMAP_SCALEFACTOR
        .min(cap_scale)
        .max(MIN_BITMAP_SCALEFACTOR)
}

fn ensure_max_png_dimension(png_bytes: Vec<u8>, max_px: u32) -> anyhow::Result<Vec<u8>> {
    let img = image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
        .context("Не удалось декодировать PNG")?;
    if img.width() <= max_px && img.height() <= max_px {
        return Ok(png_bytes);
    }
    let resized = img.resize(max_px, max_px, image::imageops::FilterType::Lanczos3);
    let mut out = Cursor::new(Vec::new());
    resized
        .write_to(&mut out, image::ImageFormat::Png)
        .context("Не удалось перекодировать уменьшенный PNG")?;
    Ok(out.into_inner())
}

fn render_content_to_png(
    content: &StrokeContent,
    with_background: bool,
    with_pattern: bool,
    margin: f64,
    max_px: u32,
) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(bounds) = content.bounds() else {
        return Ok(None);
    };
    let extents = bounds.extents();
    if extents[0] + margin * 2.0 <= 0.0 || extents[1] + margin * 2.0 <= 0.0 {
        return Ok(None);
    }

    let Some(svg) = content.gen_svg(with_background, with_pattern, false, margin)? else {
        return Ok(None);
    };
    let scale = compute_render_scale(content, margin, max_px);
    let png_bytes = svg
        .gen_image(scale)?
        .into_encoded_bytes(image::ImageFormat::Png, None)?;
    Ok(Some(ensure_max_png_dimension(png_bytes, max_px)?))
}

pub(crate) fn extract_context(engine: &Engine, mode: ContextMode) -> anyhow::Result<ExportedContext> {
    match mode {
        ContextMode::None => Ok(ExportedContext::default()),
        ContextMode::Document => {
            let all_pages = engine.extract_pages_content(SplitOrder::default());
            let mut png_images = Vec::new();

            for page in all_pages.into_iter().take(MAX_DOC_PAGES) {
                if let Some(png) = render_content_to_png(
                    &page,
                    true,
                    false,
                    DOC_PAGE_MARGIN,
                    MAX_DOC_PAGE_PNG_PX,
                )? {
                    png_images.push(png);
                }
            }

            let doc_content = engine.extract_document_content();
            let extracted_text = collect_text_strokes(&doc_content);

            if png_images.is_empty() && extracted_text.is_none() {
                return Err(anyhow!("Документ пуст"));
            }

            Ok(ExportedContext {
                png_images,
                extracted_text,
            })
        }
    }
}
