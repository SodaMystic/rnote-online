// Imports
use crate::Drawable;
use anyhow::Context;
use core::fmt::Debug;
use image::ImageReader;
use p2d::bounding_volume::{Aabb, BoundingVolume};
use p2d::math::Vector2;
use piet::RenderContext;
use rnote_compose::Transformable;
use rnote_compose::ext::{AabbExt, DAffine2Ext};
use rnote_compose::shapes::{Rectangle, Shapeable};
use serde::{Deserialize, Serialize};
use std::io::{self, Cursor};

#[non_exhaustive]
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum ImageMemoryFormat {
    R8g8b8a8Premultiplied,
    B8g8r8a8Premultiplied,
}

impl Default for ImageMemoryFormat {
    fn default() -> Self {
        Self::R8g8b8a8Premultiplied
    }
}

#[cfg(feature = "ui")]
impl TryFrom<gtk4::gdk::MemoryFormat> for ImageMemoryFormat {
    type Error = anyhow::Error;
    fn try_from(value: gtk4::gdk::MemoryFormat) -> Result<Self, Self::Error> {
        match value {
            gtk4::gdk::MemoryFormat::R8g8b8a8Premultiplied => Ok(Self::R8g8b8a8Premultiplied),
            gtk4::gdk::MemoryFormat::B8g8r8a8Premultiplied => Ok(Self::B8g8r8a8Premultiplied),
            _ => Err(anyhow::anyhow!(
                "ImageMemoryFormat try_from() gdk::MemoryFormat failed, unsupported MemoryFormat `{:?}`",
                value
            )),
        }
    }
}

#[cfg(feature = "ui")]
impl From<ImageMemoryFormat> for gtk4::gdk::MemoryFormat {
    fn from(value: ImageMemoryFormat) -> Self {
        match value {
            ImageMemoryFormat::R8g8b8a8Premultiplied => {
                gtk4::gdk::MemoryFormat::R8g8b8a8Premultiplied
            }
            ImageMemoryFormat::B8g8r8a8Premultiplied => {
                gtk4::gdk::MemoryFormat::B8g8r8a8Premultiplied
            }
        }
    }
}

impl From<ImageMemoryFormat> for piet::ImageFormat {
    fn from(value: ImageMemoryFormat) -> Self {
        match value {
            ImageMemoryFormat::R8g8b8a8Premultiplied => piet::ImageFormat::RgbaPremul,
            ImageMemoryFormat::B8g8r8a8Premultiplied => piet::ImageFormat::RgbaPremul,
        }
    }
}

/// A bitmap image.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename = "image")]
pub struct Image {
    /// The image data.
    ///
    /// Is (de)serialized with base64 encoding.
    #[serde(rename = "data", with = "crate::utils::glib_bytes_base64")]
    pub data: glib::Bytes,
    /// The target rect in the coordinate space of the document.
    #[serde(rename = "rectangle")]
    pub rectangle: Rectangle,
    /// Width of the image data.
    #[serde(rename = "pixel_width")]
    pub pixel_width: u32,
    /// Height of the image data.
    #[serde(rename = "pixel_height")]
    pub pixel_height: u32,
    /// Memory format.
    #[serde(rename = "memory_format")]
    pub memory_format: ImageMemoryFormat,
}

impl Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image")
            .field("data", &String::from("{.. no debug impl ..}"))
            .field("rect", &self.rectangle)
            .field("pixel_width", &self.pixel_width)
            .field("pixel_height", &self.pixel_height)
            .field("memory_format", &self.memory_format)
            .finish()
    }
}

impl Default for Image {
    fn default() -> Self {
        Self {
            data: glib::Bytes::from_owned(Vec::new()),
            rectangle: Rectangle::default(),
            pixel_width: 0,
            pixel_height: 0,
            memory_format: ImageMemoryFormat::default(),
        }
    }
}

impl From<image::DynamicImage> for Image {
    fn from(dynamic_image: image::DynamicImage) -> Self {
        let pixel_width = dynamic_image.width();
        let pixel_height = dynamic_image.height();
        let memory_format = ImageMemoryFormat::R8g8b8a8Premultiplied;
        let data = glib::Bytes::from_owned(dynamic_image.into_rgba8().into_raw());
        let bounds = Aabb::new(
            Vector2::ZERO,
            Vector2::new(pixel_width as f64, pixel_height as f64),
        );

        Self {
            data,
            rectangle: Rectangle::from_p2d_aabb(bounds),
            pixel_width,
            pixel_height,
            memory_format,
        }
    }
}

impl Drawable for Image {
    /// Draw itself on a [piet::RenderContext].
    ///
    /// `image_scale` has no meaning here, because the bitmap is already provided.
    fn draw(&self, cx: &mut impl piet::RenderContext, _image_scale: f64) -> anyhow::Result<()> {
        self.assert_valid()?;

        let data: std::borrow::Cow<'_, [u8]> = match self.memory_format {
            ImageMemoryFormat::R8g8b8a8Premultiplied => std::borrow::Cow::Borrowed(&self.data),
            ImageMemoryFormat::B8g8r8a8Premultiplied => {
                std::borrow::Cow::Owned(convert_image_bgra_to_rgba(
                    self.pixel_width,
                    self.pixel_height,
                    self.data.to_vec(),
                ))
            }
        };

        cx.save().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let piet_image = cx
            .make_image(
                self.pixel_width as usize,
                self.pixel_height as usize,
                &data,
                piet::ImageFormat::RgbaPremul,
            )
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        cx.transform(self.rectangle.affine.to_kurbo());
        cx.draw_image(
            &piet_image,
            self.rectangle.cuboid.local_aabb().to_kurbo_rect(),
            piet::InterpolationMode::Bilinear,
        );
        cx.restore().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        Ok(())
    }
}

impl Transformable for Image {
    fn translate(&mut self, offset: Vector2) {
        self.rectangle.translate(offset)
    }

    fn rotate(&mut self, angle: f64, center: Vector2) {
        self.rectangle.rotate(angle, center)
    }

    fn scale(&mut self, scale: Vector2) {
        self.rectangle.scale(scale)
    }
}

impl Image {
    /// Maximum allowed pixel dimension along either axis.
    pub const MAX_IMAGE_DIM_PX: u32 = 16_384;
    /// Maximum allowed raw RGBA/BGRA pixel buffer size in bytes (256 MiB).
    pub const MAX_IMAGE_DATA_BYTES: usize = 256 * 1024 * 1024;

    pub fn assert_valid(&self) -> anyhow::Result<()> {
        let bounds = self.rectangle.bounds();
        if !bounds.mins[0].is_finite()
            || !bounds.mins[1].is_finite()
            || !bounds.maxs[0].is_finite()
            || !bounds.maxs[1].is_finite()
        {
            return Err(anyhow::anyhow!(
                "Asserting image validity failed, non-finite bounds `{bounds:?}`."
            ));
        }
        bounds.assert_valid()?;

        if self.pixel_width == 0
            || self.pixel_height == 0
            || self.pixel_width > Self::MAX_IMAGE_DIM_PX
            || self.pixel_height > Self::MAX_IMAGE_DIM_PX
        {
            return Err(anyhow::anyhow!(
                "Asserting image validity failed, invalid dimensions ({}x{}).",
                self.pixel_width,
                self.pixel_height
            ));
        }

        let expected_len = (self.pixel_width as u64)
            .checked_mul(self.pixel_height as u64)
            .and_then(|px| px.checked_mul(4))
            .and_then(|bytes| usize::try_from(bytes).ok())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Asserting image validity failed, byte length overflow ({}x{}).",
                    self.pixel_width,
                    self.pixel_height
                )
            })?;

        if expected_len > Self::MAX_IMAGE_DATA_BYTES || self.data.len() != expected_len {
            return Err(anyhow::anyhow!(
                "Asserting image validity failed, invalid size or data."
            ));
        }

        Ok(())
    }

    pub fn try_from_encoded_bytes(bytes: &[u8]) -> Result<Self, anyhow::Error> {
        let reader = ImageReader::new(io::Cursor::new(bytes)).with_guessed_format()?;
        Ok(Image::from(reader.decode()?))
    }

    pub fn try_from_cairo_surface(
        mut surface: cairo::ImageSurface,
        bounds: Aabb,
    ) -> anyhow::Result<Self> {
        let width = surface.width() as u32;
        let height = surface.height() as u32;
        let data = surface.data()?.to_vec();

        #[cfg(target_endian = "little")]
        let (data, memory_format) = (data, ImageMemoryFormat::B8g8r8a8Premultiplied);
        #[cfg(not(target_endian = "little"))]
        let (data, memory_format) = (
            convert_image_bgra_to_rgba(width, height, data),
            ImageMemoryFormat::R8g8b8a8Premultiplied,
        );

        Ok(Image {
            data: glib::Bytes::from_owned(data),
            rectangle: Rectangle::from_p2d_aabb(bounds),
            pixel_width: width,
            pixel_height: height,
            memory_format,
        })
    }

    pub fn into_imgbuf(
        self,
    ) -> Result<image::ImageBuffer<image::Rgba<u8>, Vec<u8>>, anyhow::Error> {
        self.assert_valid()?;

        let rgba_bytes = match self.memory_format {
            ImageMemoryFormat::R8g8b8a8Premultiplied => self.data.to_vec(),
            ImageMemoryFormat::B8g8r8a8Premultiplied => {
                convert_image_bgra_to_rgba(self.pixel_width, self.pixel_height, self.data.to_vec())
            }
        };

        image::RgbaImage::from_vec(self.pixel_width, self.pixel_height, rgba_bytes).ok_or_else(
            || {
                anyhow::anyhow!(
                    "Creating RgbaImage from data failed for image with memory-format {:?}.",
                    self.memory_format
                )
            },
        )
    }

    /// Encodes the image into the provided format.
    ///
    /// When the format is `Jpeg`, the quality should be provided, but falls back to 93 if it is None.
    pub fn into_encoded_bytes(
        self,
        format: image::ImageFormat,
        quality: Option<u8>,
    ) -> Result<Vec<u8>, anyhow::Error> {
        const QUALITY_FALLBACK: u8 = 93;

        self.assert_valid()?;
        let mut bytes_buf: Cursor<Vec<u8>> = Cursor::new(Vec::new());
        let dynamic_image = image::DynamicImage::ImageRgba8(
            self.into_imgbuf()
                .context("Converting image to image::ImageBuffer failed.")?,
        );
        match format {
            image::ImageFormat::Jpeg => {
                image::codecs::jpeg::JpegEncoder::new_with_quality(
                    &mut bytes_buf,
                    quality.map(|q| q.clamp(0, 100)).unwrap_or(QUALITY_FALLBACK),
                )
                .encode_image(&dynamic_image)
                .context("Encode dynamic image to jpeg failed.")?;
            }
            format => {
                dynamic_image
                    .write_to(&mut bytes_buf, format)
                    .context("Encode dynamic image to format '{format}' failed.")?;
            }
        }

        Ok(bytes_buf.into_inner())
    }

    #[cfg(feature = "ui")]
    pub fn to_memtexture(&self) -> Result<gtk4::gdk::MemoryTexture, anyhow::Error> {
        self.assert_valid()?;

        let width = i32::try_from(self.pixel_width)
            .context("Image pixel_width exceeds i32::MAX for MemoryTexture")?;
        let height = i32::try_from(self.pixel_height)
            .context("Image pixel_height exceeds i32::MAX for MemoryTexture")?;
        let stride = (self.pixel_width as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("Image stride overflow"))?;

        Ok(gtk4::gdk::MemoryTexture::new(
            width,
            height,
            self.memory_format.into(),
            &self.data,
            stride,
        ))
    }

    #[cfg(feature = "ui")]
    pub fn to_rendernode(&self) -> Result<gtk4::gsk::RenderNode, anyhow::Error> {
        use crate::ext::GrapheneRectExt;
        use gtk4::{graphene, gsk, prelude::*};

        self.assert_valid()?;

        let memtexture = self.to_memtexture()?;
        let texture_node = gsk::TextureNode::new(
            &memtexture,
            &graphene::Rect::from_p2d_aabb(self.rectangle.cuboid.local_aabb()),
        )
        .upcast();
        let transform_node = gsk::TransformNode::new(
            &texture_node,
            Some(&crate::utils::affine_to_gsk(&self.rectangle.affine)),
        )
        .upcast();

        Ok(transform_node)
    }

    #[cfg(feature = "ui")]
    pub fn images_to_rendernodes<'a>(
        images: impl IntoIterator<Item = &'a Self>,
    ) -> Result<Vec<gtk4::gsk::RenderNode>, anyhow::Error> {
        images.into_iter().map(|img| img.to_rendernode()).collect()
    }

    /// Generates an image with a provided closure that draws onto a [cairo::Context].
    pub fn gen_with_cairo<F>(
        draw_func: F,
        mut bounds: Aabb,
        image_scale: f64,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce(&cairo::Context) -> anyhow::Result<()>,
    {
        bounds.ensure_positive();
        bounds.loosen(1.0);
        bounds.assert_valid()?;

        let width_scaled = ((bounds.extents()[0]) * image_scale).round() as u32;
        let height_scaled = ((bounds.extents()[1]) * image_scale).round() as u32;

        let mut image_surface = cairo::ImageSurface::create(
            cairo::Format::ARgb32,
            width_scaled as i32,
            height_scaled as i32,
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "creating image surface with dimensions ({}, {}) failed, Err: {e:?}",
                width_scaled,
                height_scaled,
            )
        })?;

        {
            let cairo_cx = cairo::Context::new(&image_surface)?;
            cairo_cx.scale(image_scale, image_scale);
            cairo_cx.translate(-bounds.mins[0], -bounds.mins[1]);
            // Apply the draw function
            draw_func(&cairo_cx)?;
        }

        let data = image_surface
            .data()
            .map_err(|e| anyhow::anyhow!("accessing image surface data failed, Err: {e:?}"))?
            .to_vec();

        #[cfg(target_endian = "little")]
        let (data, memory_format) = (data, ImageMemoryFormat::B8g8r8a8Premultiplied);
        #[cfg(not(target_endian = "little"))]
        let (data, memory_format) = (
            convert_image_bgra_to_rgba(width_scaled, height_scaled, data),
            ImageMemoryFormat::R8g8b8a8Premultiplied,
        );

        Ok(Image {
            data: glib::Bytes::from_owned(data),
            rectangle: Rectangle::from_p2d_aabb(bounds),
            pixel_width: width_scaled,
            pixel_height: height_scaled,
            memory_format,
        })
    }

    /// Generates an image with a provided closure that draws onto a [piet_cairo::CairoRenderContext].
    pub fn gen_with_piet<F>(draw_func: F, bounds: Aabb, image_scale: f64) -> anyhow::Result<Self>
    where
        F: FnOnce(&mut piet_cairo::CairoRenderContext) -> anyhow::Result<()>,
    {
        let cairo_draw_fn = move |cairo_cx: &cairo::Context| -> anyhow::Result<()> {
            let mut piet_cx = piet_cairo::CairoRenderContext::new(cairo_cx);
            // Apply the draw function
            draw_func(&mut piet_cx)?;
            piet_cx
                .finish()
                .map_err(|e| anyhow::anyhow!("finishing piet context failed, Err: {e:?}"))?;
            Ok(())
        };

        Self::gen_with_cairo(cairo_draw_fn, bounds, image_scale)
    }
}

pub(super) fn convert_image_bgra_to_rgba(_width: u32, _height: u32, mut bytes: Vec<u8>) -> Vec<u8> {
    for src in bytes.as_chunks_mut::<4>().0 {
        let (blue, green, red, alpha) = (src[0], src[1], src[2], src[3]);
        src[0] = red;
        src[1] = green;
        src[2] = blue;
        src[3] = alpha;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assert_valid_rejects_u32_overflow_and_oversized_dimensions() {
        // 4 * 65536 * 16384 == 2^32, which wraps to 0 in u32 and overflows in debug builds.
        let wrapping_img = Image {
            data: glib::Bytes::from_owned(Vec::new()),
            rectangle: Rectangle::default(),
            pixel_width: 65536,
            pixel_height: 16384,
            memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
        };
        assert!(wrapping_img.assert_valid().is_err());

        let max_dims_img = Image {
            data: glib::Bytes::from_owned(Vec::new()),
            rectangle: Rectangle::default(),
            pixel_width: u32::MAX,
            pixel_height: u32::MAX,
            memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
        };
        assert!(max_dims_img.assert_valid().is_err());

        // Within MAX_IMAGE_DIM_PX per axis, but exceeds MAX_IMAGE_DATA_BYTES (1 GiB > 256 MiB)
        let huge_area_img = Image {
            data: glib::Bytes::from_owned(Vec::new()),
            rectangle: Rectangle::default(),
            pixel_width: Image::MAX_IMAGE_DIM_PX,
            pixel_height: Image::MAX_IMAGE_DIM_PX,
            memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
        };
        assert!(huge_area_img.assert_valid().is_err());

        // Valid 2x2 RGBA image passes.
        let valid_img = Image {
            data: glib::Bytes::from_owned(vec![0u8; 2 * 2 * 4]),
            rectangle: Rectangle::default(),
            pixel_width: 2,
            pixel_height: 2,
            memory_format: ImageMemoryFormat::R8g8b8a8Premultiplied,
        };
        assert!(valid_img.assert_valid().is_ok());
    }
}
