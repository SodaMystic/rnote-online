//! Content-addressed image blob encoding, caching, and HTTP transport for online rooms.
//!
//! Large `bitmapimage` strokes are compressed as JPEG (opaque, quality 85) or PNG (alpha),
//! optionally downscaled so the longer side is at most `MAX_IMAGE_WIRE_DIM_PX`, uploaded via
//! `PUT {room_url}/blobs/{sha256}`, and referenced by SHA-256 in durable stroke JSON.
//! The `.rnote` file format and `rnote-engine` structs remain completely untouched.

use super::RequestError;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::{
    DynamicImage, ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
    imageops::FilterType,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    io::{Cursor, Read},
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) const MAX_STATE_BYTES: usize = 24 * 1024 * 1024;
pub(crate) const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_IMAGE_WIRE_DIM_PX: u32 = 2048;

const MAX_DECODE_DIM_PX: u32 = 8_192;
const MAX_DECODE_RGBA_BYTES: usize = 64 * 1024 * 1024;
const MAX_BYTES_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RAW_TO_META_ENTRIES: usize = 512;
const MAX_UPLOADED_ENTRIES: usize = 2048;
const JPEG_QUALITY: u8 = 85;
const PNG_MAGIC: &[u8; 8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const JPEG_MAGIC: &[u8; 3] = &[0xFF, 0xD8, 0xFF];
const PREMUL_RGBA_FORMAT: &str = "R8g8b8a8Premultiplied";
const PREMUL_BGRA_FORMAT: &str = "B8g8r8a8Premultiplied";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobFormat {
    Png,
    Jpeg,
}

impl BlobFormat {
    pub(crate) fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }

    fn image_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EncodedBlob {
    pub(crate) sha256: String,
    pub(crate) format: BlobFormat,
    pub(crate) bytes: Vec<u8>,
    pub(crate) pixel_width: u32,
    pub(crate) pixel_height: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct BlobMeta {
    pub(crate) sha256: String,
    pub(crate) format: BlobFormat,
    pub(crate) pixel_width: u32,
    pub(crate) pixel_height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadOutcome {
    Uploaded,
    AlreadyPresent,
    TooLarge,
    EndpointUnavailable,
}

#[derive(Debug)]
pub(crate) struct PrepareResult {
    pub(crate) upserts: BTreeMap<String, Value>,
    pub(crate) skipped_too_large: Vec<String>,
    pub(crate) blobs_unsupported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RawMetaKey {
    raw_sha256: [u8; 32],
    pixel_width: u32,
    pixel_height: u32,
    is_bgra: bool,
}

impl RawMetaKey {
    fn new(raw_b64: &str, pixel_width: u32, pixel_height: u32, is_bgra: bool) -> Self {
        let digest = Sha256::digest(raw_b64.as_bytes());
        let mut raw_sha256 = [0u8; 32];
        raw_sha256.copy_from_slice(&digest);
        Self {
            raw_sha256,
            pixel_width,
            pixel_height,
            is_bgra,
        }
    }
}

#[derive(Debug)]
struct CachedBlobMeta {
    meta: BlobMeta,
    last_used: u64,
}

#[derive(Debug)]
struct CachedBlobBytes {
    bytes: Arc<Vec<u8>>,
    last_used: u64,
}

#[derive(Debug, Default)]
struct BlobStoreInner {
    uploaded: HashMap<String, u64>,
    bytes_cache: HashMap<String, CachedBlobBytes>,
    bytes_cache_total: usize,
    bytes_cache_clock: u64,
    raw_to_meta: HashMap<RawMetaKey, CachedBlobMeta>,
    blobs_unsupported: bool,
}

impl BlobStoreInner {
    fn next_clock(&mut self) -> u64 {
        self.bytes_cache_clock = self.bytes_cache_clock.wrapping_add(1);
        self.bytes_cache_clock
    }

    fn is_uploaded(&mut self, sha256: &str) -> bool {
        let tick = self.next_clock();
        if let Some(last_used) = self.uploaded.get_mut(sha256) {
            *last_used = tick;
            true
        } else {
            false
        }
    }

    fn mark_uploaded_with_limit(&mut self, sha256: String, max_entries: usize) {
        if max_entries == 0 {
            return;
        }
        if !self.uploaded.contains_key(&sha256) {
            while self.uploaded.len() >= max_entries {
                let Some(oldest_key) = self
                    .uploaded
                    .iter()
                    .min_by_key(|(_, last_used)| **last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.uploaded.remove(&oldest_key);
            }
        }
        let tick = self.next_clock();
        self.uploaded.insert(sha256, tick);
    }

    fn insert_raw_meta_with_limit(
        &mut self,
        key: RawMetaKey,
        meta: BlobMeta,
        max_entries: usize,
    ) {
        if max_entries == 0 {
            return;
        }
        if !self.raw_to_meta.contains_key(&key) {
            while self.raw_to_meta.len() >= max_entries {
                let Some(oldest_key) = self
                    .raw_to_meta
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| *k)
                else {
                    break;
                };
                self.raw_to_meta.remove(&oldest_key);
            }
        }
        let last_used = self.next_clock();
        self.raw_to_meta
            .insert(key, CachedBlobMeta { meta, last_used });
    }

    fn get_raw_meta(&mut self, key: &RawMetaKey) -> Option<BlobMeta> {
        let tick = self.next_clock();
        let entry = self.raw_to_meta.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.meta.clone())
    }

    fn insert_bytes(&mut self, sha256: String, bytes: Arc<Vec<u8>>) {
        self.insert_bytes_with_limit(sha256, bytes, MAX_BYTES_CACHE_BYTES);
    }

    fn insert_bytes_with_limit(&mut self, sha256: String, bytes: Arc<Vec<u8>>, max_bytes: usize) {
        let len = bytes.len();
        if len > max_bytes {
            return;
        }
        if let Some(old) = self.bytes_cache.remove(&sha256) {
            self.bytes_cache_total = self.bytes_cache_total.saturating_sub(old.bytes.len());
        }
        while self.bytes_cache_total.saturating_add(len) > max_bytes {
            let Some(oldest_key) = self
                .bytes_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = self.bytes_cache.remove(&oldest_key) {
                self.bytes_cache_total =
                    self.bytes_cache_total.saturating_sub(evicted.bytes.len());
            }
        }
        let last_used = self.next_clock();
        self.bytes_cache_total += len;
        self.bytes_cache
            .insert(sha256, CachedBlobBytes { bytes, last_used });
    }

    fn get_bytes(&mut self, sha256: &str) -> Option<Arc<Vec<u8>>> {
        let tick = self.next_clock();
        let entry = self.bytes_cache.get_mut(sha256)?;
        entry.last_used = tick;
        Some(entry.bytes.clone())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct BlobStore {
    inner: Arc<Mutex<BlobStoreInner>>,
}

impl BlobStore {
    fn is_uploaded(&self, sha256: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_uploaded(sha256)
    }

    fn mark_uploaded(&self, sha256: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mark_uploaded_with_limit(sha256.to_owned(), MAX_UPLOADED_ENTRIES);
    }

    fn get_bytes(&self, sha256: &str) -> Option<Arc<Vec<u8>>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_bytes(sha256)
    }

    fn put_bytes(&self, sha256: String, bytes: Arc<Vec<u8>>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert_bytes(sha256, bytes);
    }

    fn get_raw_meta(&self, key: &RawMetaKey) -> Option<BlobMeta> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_raw_meta(key)
    }

    fn put_raw_meta(&self, key: RawMetaKey, meta: BlobMeta) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert_raw_meta_with_limit(key, meta, MAX_RAW_TO_META_ENTRIES);
    }

    pub(crate) fn is_blobs_unsupported(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .blobs_unsupported
    }

    fn mark_blobs_unsupported(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .blobs_unsupported = true;
    }
}

fn is_room_expired_404_body(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    text.to_ascii_lowercase().contains("room not found")
}

pub(crate) fn preflight_check_commit_size(encoded_bytes_len: usize, max_bytes: usize) -> bool {
    encoded_bytes_len <= max_bytes
}

pub(crate) fn is_bitmapimage_stroke(value: &Value) -> bool {
    value
        .get("stroke")
        .and_then(|s| s.get("bitmapimage"))
        .is_some()
}

pub(crate) fn has_inline_bitmap_data(value: &Value) -> bool {
    image_object_ref(value)
        .and_then(|img| img.get("data"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

pub(crate) fn has_blob_ref(value: &Value) -> bool {
    image_object_ref(value)
        .and_then(|img| img.get("blob"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn image_object_ref(value: &Value) -> Option<&Map<String, Value>> {
    value
        .get("stroke")
        .and_then(|s| s.get("bitmapimage"))
        .and_then(|b| b.get("image"))
        .and_then(Value::as_object)
}

fn image_object_mut(value: &mut Value) -> Option<&mut Map<String, Value>> {
    value
        .get_mut("stroke")
        .and_then(|s| s.get_mut("bitmapimage"))
        .and_then(|b| b.get_mut("image"))
        .and_then(Value::as_object_mut)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn detect_blob_format(bytes: &[u8]) -> Result<BlobFormat> {
    if bytes.starts_with(PNG_MAGIC) {
        Ok(BlobFormat::Png)
    } else if bytes.starts_with(JPEG_MAGIC) {
        Ok(BlobFormat::Jpeg)
    } else {
        bail!("unsupported image blob format (expected PNG or JPEG)")
    }
}

fn scaled_dimensions(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    if width.max(height) <= max_dim {
        return (width, height);
    }
    if width >= height {
        let new_h = ((height as f64 * max_dim as f64) / width as f64)
            .round()
            .clamp(1.0, max_dim as f64) as u32;
        (max_dim, new_h)
    } else {
        let new_w = ((width as f64 * max_dim as f64) / height as f64)
            .round()
            .clamp(1.0, max_dim as f64) as u32;
        (new_w, max_dim)
    }
}

/// Encode raw premultiplied RGBA/BGRA image bytes for network transport:
/// - Converts BGRA -> RGBA when `bgra` is true.
/// - Un-premultiplies RGB where `0 < alpha < 255`.
/// - Downscales with `FilterType::Triangle` if `width.max(height) > MAX_IMAGE_WIRE_DIM_PX`.
/// - Encodes opaque images as JPEG (quality 85) and transparent images as PNG.
pub(crate) fn encode_image_for_network(
    raw_bytes: &[u8],
    width: u32,
    height: u32,
    bgra: bool,
) -> Result<EncodedBlob> {
    if width == 0 || height == 0 {
        bail!("image dimensions must be positive");
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("image dimensions overflow")?;
    if raw_bytes.len() != expected_len {
        bail!(
            "image byte length mismatch: expected {expected_len}, got {}",
            raw_bytes.len()
        );
    }

    let (target_w, target_h) = scaled_dimensions(width, height, MAX_IMAGE_WIRE_DIM_PX);
    let needs_resize = target_w != width || target_h != height;

    // Fast path: opaque RGBA image that already fits wire dimensions.
    // Scan alpha first so we allocate only a single 0.75x RGB buffer for JPEG encoding.
    if !bgra && !needs_resize && !raw_bytes.chunks_exact(4).any(|px| px[3] < 255) {
        let rgb_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(3))
            .context("image dimensions overflow")?;
        let mut rgb = Vec::with_capacity(rgb_len);
        for px in raw_bytes.chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]);
        }
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
        encoder
            .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
            .context("failed to encode JPEG blob")?;
        drop(rgb);
        let sha256 = sha256_hex(&bytes);
        return Ok(EncodedBlob {
            sha256,
            format: BlobFormat::Jpeg,
            bytes,
            pixel_width: width,
            pixel_height: height,
        });
    }

    let mut rgba = Vec::with_capacity(expected_len);
    let mut has_transparency = false;
    for px in raw_bytes.chunks_exact(4) {
        let (r, g, b, a) = if bgra {
            (px[2], px[1], px[0], px[3])
        } else {
            (px[0], px[1], px[2], px[3])
        };
        if a == 0 {
            has_transparency = true;
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if a < 255 {
            has_transparency = true;
            let af = a as f32;
            let ur = (r as f32 * 255.0 / af).round().clamp(0.0, 255.0) as u8;
            let ug = (g as f32 * 255.0 / af).round().clamp(0.0, 255.0) as u8;
            let ub = (b as f32 * 255.0 / af).round().clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[ur, ug, ub, a]);
        } else {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }

    let mut img =
        RgbaImage::from_raw(width, height, rgba).context("failed to build RGBA image buffer")?;
    if needs_resize {
        img = image::imageops::resize(&img, target_w, target_h, FilterType::Triangle);
    }
    let final_w = img.width();
    let final_h = img.height();

    let mut bytes = Vec::new();
    let format = if !has_transparency {
        let rgb = DynamicImage::ImageRgba8(img).into_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
        encoder
            .encode(
                rgb.as_raw(),
                final_w,
                final_h,
                image::ExtendedColorType::Rgb8,
            )
            .context("failed to encode JPEG blob")?;
        BlobFormat::Jpeg
    } else {
        let encoder = PngEncoder::new(&mut bytes);
        encoder
            .write_image(
                img.as_raw(),
                final_w,
                final_h,
                image::ExtendedColorType::Rgba8,
            )
            .context("failed to encode PNG blob")?;
        BlobFormat::Png
    };

    let sha256 = sha256_hex(&bytes);
    Ok(EncodedBlob {
        sha256,
        format,
        bytes,
        pixel_width: final_w,
        pixel_height: final_h,
    })
}

/// Verify SHA-256 and magic bytes, decode PNG/JPEG safely with dimension/alloc limits,
/// and return premultiplied RGBA pixels matching `ImageMemoryFormat::R8g8b8a8Premultiplied`.
pub(crate) fn decode_blob_to_premul_rgba(
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<(Vec<u8>, u32, u32)> {
    if !is_valid_sha256(expected_sha256) {
        bail!("invalid blob sha256 digest");
    }
    if bytes.len() > MAX_BLOB_BYTES {
        bail!("blob exceeds maximum size ({} bytes)", bytes.len());
    }
    let format = detect_blob_format(bytes)?;
    let actual_sha256 = sha256_hex(bytes);
    if actual_sha256 != expected_sha256 {
        bail!("blob sha256 mismatch: expected {expected_sha256}, got {actual_sha256}");
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIM_PX);
    limits.max_image_height = Some(MAX_DECODE_DIM_PX);
    limits.max_alloc = Some(MAX_DECODE_RGBA_BYTES as u64);

    let mut dim_reader = ImageReader::with_format(Cursor::new(bytes), format.image_format());
    dim_reader.limits(limits.clone());
    let (w, h) = dim_reader
        .into_dimensions()
        .context("failed to read image blob dimensions")?;
    if w == 0 || h == 0 || w > MAX_DECODE_DIM_PX || h > MAX_DECODE_DIM_PX {
        bail!("decoded image dimensions out of bounds: {w}x{h}");
    }
    let rgba_len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .context("decoded image size overflow")?;
    if rgba_len > MAX_DECODE_RGBA_BYTES {
        bail!("decoded image exceeds maximum RGBA size ({rgba_len} bytes)");
    }

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.image_format());
    reader.limits(limits);
    let mut rgba = reader
        .decode()
        .context("failed to decode image blob")?
        .into_rgba8()
        .into_raw();

    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            let af = a as u16;
            px[0] = ((px[0] as u16 * af + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * af + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * af + 127) / 255) as u8;
        }
    }

    Ok((rgba, w, h))
}

fn upload_blob_sync(
    agent: &ureq::Agent,
    room_url: &str,
    sha256: &str,
    format: BlobFormat,
    bytes: &[u8],
) -> Result<UploadOutcome, RequestError> {
    if bytes.len() > MAX_BLOB_BYTES {
        return Ok(UploadOutcome::TooLarge);
    }
    let blob_url = format!("{room_url}/blobs/{sha256}");
    let mut attempt = 0usize;
    loop {
        let result = agent
            .put(&blob_url)
            .set("Content-Type", format.content_type())
            .send_bytes(bytes);
        match result {
            Ok(resp) => {
                let status = resp.status();
                return match status {
                    201 => Ok(UploadOutcome::Uploaded),
                    200 => Ok(UploadOutcome::AlreadyPresent),
                    413 => Ok(UploadOutcome::TooLarge),
                    _ => Err(RequestError {
                        status: Some(status),
                        retryable: false,
                        message: format!("Сервер вернул HTTP {status} при загрузке изображения"),
                    }),
                };
            }
            Err(ureq::Error::Status(413, _)) => return Ok(UploadOutcome::TooLarge),
            Err(ureq::Error::Status(404, resp)) => {
                let mut body = Vec::new();
                let _ = resp.into_reader().take(256).read_to_end(&mut body);
                if is_room_expired_404_body(&body) {
                    return Err(RequestError {
                        status: Some(404),
                        retryable: false,
                        message: "Комната не найдена или срок её жизни истёк (HTTP 404)".to_owned(),
                    });
                }
                return Ok(UploadOutcome::EndpointUnavailable);
            }
            Err(ureq::Error::Status(code, _)) => {
                let retryable = matches!(code, 408 | 429 | 500 | 502 | 503 | 504);
                let err = RequestError {
                    status: Some(code),
                    retryable,
                    message: match code {
                        404 => "Комната не найдена или срок её жизни истёк (HTTP 404)".to_owned(),
                        413 => "Превышен лимит размера изображения на сервере (HTTP 413)".to_owned(),
                        _ => format!("Сервер вернул HTTP {code} при загрузке изображения"),
                    },
                };
                if retryable && attempt < 2 {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                    continue;
                }
                return Err(err);
            }
            Err(_) => {
                if attempt < 2 {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                    continue;
                }
                return Err(RequestError {
                    status: None,
                    retryable: true,
                    message: "Не удалось загрузить изображение (ошибка сети)".to_owned(),
                });
            }
        }
    }
}

fn download_blob_sync(
    agent: &ureq::Agent,
    room_url: &str,
    sha256: &str,
) -> Result<Arc<Vec<u8>>, RequestError> {
    if !is_valid_sha256(sha256) {
        return Err(RequestError {
            status: None,
            retryable: false,
            message: "Некорректный идентификатор изображения (SHA-256)".to_owned(),
        });
    }
    let blob_url = format!("{room_url}/blobs/{sha256}");
    let mut attempt = 0usize;
    loop {
        let result = agent.get(&blob_url).call();
        match result {
            Ok(resp) => {
                let status = resp.status();
                if (300..400).contains(&status) {
                    return Err(RequestError {
                        status: Some(status),
                        retryable: false,
                        message: format!(
                            "Сервер вернул перенаправление HTTP {status} при загрузке изображения"
                        ),
                    });
                }
                let mut bytes = Vec::new();
                resp.into_reader()
                    .take(MAX_BLOB_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| RequestError {
                        status: Some(status),
                        retryable: true,
                        message: "Обрыв соединения при скачивании изображения".to_owned(),
                    })?;
                if bytes.len() > MAX_BLOB_BYTES {
                    return Err(RequestError {
                        status: Some(status),
                        retryable: false,
                        message: "Скачанное изображение превышает допустимый размер".to_owned(),
                    });
                }
                return Ok(Arc::new(bytes));
            }
            Err(ureq::Error::Status(code, _)) => {
                let retryable = matches!(code, 408 | 429 | 500 | 502 | 503 | 504);
                if retryable && attempt < 2 {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                    continue;
                }
                return Err(RequestError {
                    status: Some(code),
                    retryable,
                    message: format!("Сервер вернул HTTP {code} при скачивании изображения"),
                });
            }
            Err(_) => {
                if attempt < 2 {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                    continue;
                }
                return Err(RequestError {
                    status: None,
                    retryable: true,
                    message: "Не удалось скачать изображение (ошибка сети)".to_owned(),
                });
            }
        }
    }
}

#[allow(dead_code)]
pub(crate) async fn upload_blob(
    agent: ureq::Agent,
    room_url: String,
    blob: EncodedBlob,
) -> Result<UploadOutcome, RequestError> {
    blocking::unblock(move || {
        upload_blob_sync(&agent, &room_url, &blob.sha256, blob.format, &blob.bytes)
    })
    .await
}

#[allow(dead_code)]
pub(crate) async fn download_blob(
    agent: ureq::Agent,
    room_url: String,
    sha256: String,
) -> Result<Arc<Vec<u8>>, RequestError> {
    blocking::unblock(move || download_blob_sync(&agent, &room_url, &sha256)).await
}

fn rewrite_image_as_blob(img: &mut Map<String, Value>, meta: &BlobMeta) {
    img.insert("data".to_owned(), Value::String(String::new()));
    img.insert("blob".to_owned(), Value::String(meta.sha256.clone()));
    img.insert(
        "blob_format".to_owned(),
        Value::String(meta.format.as_str().to_owned()),
    );
    img.insert("pixel_width".to_owned(), Value::from(meta.pixel_width));
    img.insert("pixel_height".to_owned(), Value::from(meta.pixel_height));
    img.insert(
        "memory_format".to_owned(),
        Value::String(PREMUL_RGBA_FORMAT.to_owned()),
    );
}

fn encode_raw_bitmap_value(
    value: &Value,
    store: &BlobStore,
    bypass_raw_meta_cache: bool,
) -> Result<(BlobMeta, Option<Arc<Vec<u8>>>)> {
    let img = image_object_ref(value).context("stroke is not a bitmapimage")?;
    let raw_b64 = img
        .get("data")
        .and_then(Value::as_str)
        .context("bitmapimage missing data string")?;
    let width = img
        .get("pixel_width")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .context("bitmapimage invalid pixel_width")?;
    let height = img
        .get("pixel_height")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .context("bitmapimage invalid pixel_height")?;
    let bgra = matches!(
        img.get("memory_format").and_then(Value::as_str),
        Some(PREMUL_BGRA_FORMAT)
    );
    let raw_key = RawMetaKey::new(raw_b64, width, height, bgra);
    if !bypass_raw_meta_cache {
        if let Some(meta) = store.get_raw_meta(&raw_key) {
            let cached_bytes = store.get_bytes(&meta.sha256);
            return Ok((meta, cached_bytes));
        }
    }

    let raw_bytes = BASE64_STANDARD
        .decode(raw_b64)
        .context("bitmapimage invalid base64 data")?;
    let encoded = encode_image_for_network(&raw_bytes, width, height, bgra)?;
    drop(raw_bytes);
    let meta = BlobMeta {
        sha256: encoded.sha256.clone(),
        format: encoded.format,
        pixel_width: encoded.pixel_width,
        pixel_height: encoded.pixel_height,
    };
    let bytes = Arc::new(encoded.bytes);
    store.put_raw_meta(raw_key, meta.clone());
    store.put_bytes(meta.sha256.clone(), bytes.clone());
    Ok((meta, Some(bytes)))
}

fn encode_and_cache_bitmap_value(
    value: &Value,
    store: &BlobStore,
) -> Result<(BlobMeta, Option<Arc<Vec<u8>>>)> {
    encode_raw_bitmap_value(value, store, false)
}

/// Convert inline `bitmapimage` strokes into content-addressed blob references off the UI thread.
///
/// Images that exceed `MAX_BLOB_BYTES` or receive HTTP `413` from the blob endpoint are skipped
/// (returned in `skipped_too_large`) so all other strokes continue syncing normally.
pub(crate) async fn prepare_outgoing_upserts(
    agent: ureq::Agent,
    room_url: String,
    upserts: BTreeMap<String, Value>,
    store: BlobStore,
) -> Result<PrepareResult> {
    if store.is_blobs_unsupported() || !upserts.values().any(has_inline_bitmap_data) {
        return Ok(PrepareResult {
            upserts,
            skipped_too_large: Vec::new(),
            blobs_unsupported: false,
        });
    }
    blocking::unblock(move || {
        let mut out = BTreeMap::new();
        let mut skipped_too_large = Vec::new();

        for (id, mut value) in upserts {
            if !has_inline_bitmap_data(&value) {
                out.insert(id, value);
                continue;
            }
            let (mut meta, cached_bytes) = match encode_and_cache_bitmap_value(&value, &store) {
                Ok(res) => res,
                Err(err) => {
                    tracing::warn!(%id, error = %err, "Failed to encode bitmapimage for network; skipping stroke");
                    skipped_too_large.push(id);
                    continue;
                }
            };

            if !store.is_uploaded(&meta.sha256) {
                let bytes = match cached_bytes {
                    Some(b) => b,
                    None => {
                        // Cache was evicted after raw_to_meta hit; re-encode from original raw value.
                        match encode_raw_bitmap_value(&value, &store, true) {
                            Ok((reencoded_meta, Some(arc))) => {
                                meta = reencoded_meta;
                                arc
                            }
                            Err(err) => {
                                tracing::warn!(
                                    %id,
                                    error = %err,
                                    "Failed to re-encode evicted bitmapimage for network; skipping stroke"
                                );
                                skipped_too_large.push(id);
                                continue;
                            }
                            Ok((_, None)) => {
                                tracing::warn!(
                                    %id,
                                    "Re-encoded evicted bitmapimage unexpectedly lacked bytes; skipping stroke"
                                );
                                skipped_too_large.push(id);
                                continue;
                            }
                        }
                    }
                };
                if bytes.len() > MAX_BLOB_BYTES {
                    tracing::warn!(
                        %id,
                        sha256 = %meta.sha256,
                        size = bytes.len(),
                        "Compressed image exceeds MAX_BLOB_BYTES; skipping stroke"
                    );
                    skipped_too_large.push(id);
                    continue;
                }
                match upload_blob_sync(&agent, &room_url, &meta.sha256, meta.format, &bytes) {
                    Ok(UploadOutcome::Uploaded | UploadOutcome::AlreadyPresent) => {
                        store.mark_uploaded(&meta.sha256);
                    }
                    Ok(UploadOutcome::TooLarge) => {
                        tracing::warn!(
                            %id,
                            sha256 = %meta.sha256,
                            "Server returned HTTP 413 for image blob; skipping stroke"
                        );
                        skipped_too_large.push(id);
                        continue;
                    }
                    Ok(UploadOutcome::EndpointUnavailable) => {
                        tracing::warn!(
                            %id,
                            "Server does not expose /blobs endpoint (HTTP 404); falling back to inline images within 24 MiB"
                        );
                        store.mark_blobs_unsupported();
                        // Return empty map so caller re-exports inline strokes from engine.store
                        // without cloning the entire batch up front.
                        return Ok(PrepareResult {
                            upserts: BTreeMap::new(),
                            skipped_too_large: Vec::new(),
                            blobs_unsupported: true,
                        });
                    }
                    Err(err) => {
                        return Err(anyhow!(err));
                    }
                }
            }

            if let Some(img) = image_object_mut(&mut value) {
                rewrite_image_as_blob(img, &meta);
            }
            out.insert(id, value);
        }

        Ok(PrepareResult {
            upserts: out,
            skipped_too_large,
            blobs_unsupported: false,
        })
    })
    .await
}

/// Hydrate any blob-referenced `bitmapimage` strokes back into inline premultiplied RGBA base64
/// JSON suitable for `rnote-engine`. Download or decode errors skip only the affected stroke.
pub(crate) async fn hydrate_incoming_upserts(
    agent: ureq::Agent,
    room_url: String,
    upserts: BTreeMap<String, Value>,
    store: BlobStore,
) -> (BTreeMap<String, Value>, usize) {
    if !upserts.values().any(has_blob_ref) {
        return (upserts, 0);
    }
    blocking::unblock(move || hydrate_incoming_upserts_sync(&agent, &room_url, upserts, &store))
        .await
}

fn hydrate_incoming_upserts_sync(
    agent: &ureq::Agent,
    room_url: &str,
    upserts: BTreeMap<String, Value>,
    store: &BlobStore,
) -> (BTreeMap<String, Value>, usize) {
    let mut out = BTreeMap::new();
    let mut skipped = 0usize;

    for (id, mut value) in upserts {
        let sha256 = match image_object_ref(&value)
            .and_then(|img| img.get("blob"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(s) => s.to_owned(),
            None => {
                out.insert(id, value);
                continue;
            }
        };

        if !is_valid_sha256(&sha256) {
            tracing::warn!(%id, %sha256, "Skipping remote bitmapimage with invalid blob digest");
            skipped += 1;
            continue;
        }

        let bytes = match store.get_bytes(&sha256) {
            Some(cached) => cached,
            None => match download_blob_sync(agent, room_url, &sha256) {
                Ok(downloaded) => {
                    store.put_bytes(sha256.clone(), downloaded.clone());
                    store.mark_uploaded(&sha256);
                    downloaded
                }
                Err(err) => {
                    tracing::warn!(
                        %id,
                        %sha256,
                        error = %err,
                        "Failed to download remote image blob; skipping stroke"
                    );
                    skipped += 1;
                    continue;
                }
            },
        };

        let (rgba, w, h) = match decode_blob_to_premul_rgba(&bytes, &sha256) {
            Ok(decoded) => decoded,
            Err(err) => {
                tracing::warn!(
                    %id,
                    %sha256,
                    error = %err,
                    "Failed to decode remote image blob; skipping stroke"
                );
                skipped += 1;
                continue;
            }
        };

        let b64 = BASE64_STANDARD.encode(&rgba);
        if let Some(img) = image_object_mut(&mut value) {
            img.insert("data".to_owned(), Value::String(b64));
            img.insert(
                "memory_format".to_owned(),
                Value::String(PREMUL_RGBA_FORMAT.to_owned()),
            );
            img.insert("pixel_width".to_owned(), Value::from(w));
            img.insert("pixel_height".to_owned(), Value::from(h));
            img.remove("blob");
            img.remove("blob_format");
        }
        out.insert(id, value);
    }

    (out, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn solid_rgba(w: u32, h: u32, r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            out.extend_from_slice(&[r, g, b, a]);
        }
        out
    }

    fn bitmap_stroke_json(raw_b64: &str, width: u32, height: u32, x: f64) -> Value {
        json!({
            "stroke": {
                "bitmapimage": {
                    "image": {
                        "data": raw_b64,
                        "pixel_width": width,
                        "pixel_height": height,
                        "memory_format": PREMUL_RGBA_FORMAT,
                        "rectangle": {
                            "cuboid": { "half_extents": [width as f64 / 2.0, height as f64 / 2.0] },
                            "transform": { "affine": [1.0, 0.0, 0.0, 1.0, x, 0.0] }
                        }
                    },
                    "rectangle": {
                        "cuboid": { "half_extents": [width as f64 / 2.0, height as f64 / 2.0] },
                        "transform": { "affine": [1.0, 0.0, 0.0, 1.0, x, 0.0] }
                    }
                }
            },
            "layer": "user_layer",
            "chrono_t": 1
        })
    }

    #[test]
    fn opaque_encodes_jpeg_and_roundtrips() {
        let raw = solid_rgba(64, 48, 40, 120, 200, 255);
        let blob = encode_image_for_network(&raw, 64, 48, false).unwrap();
        assert_eq!(blob.format, BlobFormat::Jpeg);
        assert_eq!(blob.pixel_width, 64);
        assert_eq!(blob.pixel_height, 48);
        assert!(is_valid_sha256(&blob.sha256));
        assert!(blob.bytes.starts_with(JPEG_MAGIC));

        let (decoded, w, h) = decode_blob_to_premul_rgba(&blob.bytes, &blob.sha256).unwrap();
        assert_eq!((w, h), (64, 48));
        assert_eq!(decoded.len(), raw.len());
        // Check first pixel close to original RGB and opaque alpha.
        assert!((decoded[0] as i16 - 40).abs() <= 8);
        assert!((decoded[1] as i16 - 120).abs() <= 8);
        assert!((decoded[2] as i16 - 200).abs() <= 8);
        assert_eq!(decoded[3], 255);
    }

    #[test]
    fn transparent_encodes_png_and_preserves_premultiplied_alpha() {
        // Premultiplied 50% alpha red: R=128, G=0, B=0, A=128.
        let mut raw = solid_rgba(16, 16, 128, 0, 0, 128);
        // Set one pixel fully transparent with non-zero garbage RGB to verify clearing.
        raw[0] = 99;
        raw[1] = 88;
        raw[2] = 77;
        raw[3] = 0;

        let blob = encode_image_for_network(&raw, 16, 16, false).unwrap();
        assert_eq!(blob.format, BlobFormat::Png);
        assert!(blob.bytes.starts_with(PNG_MAGIC));

        let (decoded, w, h) = decode_blob_to_premul_rgba(&blob.bytes, &blob.sha256).unwrap();
        assert_eq!((w, h), (16, 16));
        assert_eq!(&decoded[0..4], &[0, 0, 0, 0]);
        // Pixel 1 should remain premultiplied around (128, 0, 0, 128).
        assert!((decoded[4] as i16 - 128).abs() <= 2);
        assert_eq!(decoded[5], 0);
        assert_eq!(decoded[6], 0);
        assert_eq!(decoded[7], 128);
    }

    #[test]
    fn bgra_input_swaps_to_rgba() {
        // BGRA blue=220, green=100, red=20, alpha=255.
        let raw = solid_rgba(8, 8, 220, 100, 20, 255);
        let blob = encode_image_for_network(&raw, 8, 8, true).unwrap();
        let (decoded, _, _) = decode_blob_to_premul_rgba(&blob.bytes, &blob.sha256).unwrap();
        assert!((decoded[0] as i16 - 20).abs() <= 8);
        assert!((decoded[1] as i16 - 100).abs() <= 8);
        assert!((decoded[2] as i16 - 220).abs() <= 8);
        assert_eq!(decoded[3], 255);
    }

    #[test]
    fn downscales_larger_than_2048_preserving_aspect_ratio() {
        let raw = solid_rgba(4096, 2048, 10, 20, 30, 255);
        let blob = encode_image_for_network(&raw, 4096, 2048, false).unwrap();
        assert_eq!(blob.pixel_width, 2048);
        assert_eq!(blob.pixel_height, 1024);

        let raw_tall = solid_rgba(1000, 3000, 10, 20, 30, 255);
        let blob_tall = encode_image_for_network(&raw_tall, 1000, 3000, false).unwrap();
        assert_eq!(blob_tall.pixel_height, 2048);
        assert_eq!(blob_tall.pixel_width, 683);
    }

    #[test]
    fn decode_rejects_sha_mismatch_and_non_image_magic() {
        let raw = solid_rgba(4, 4, 255, 0, 0, 255);
        let blob = encode_image_for_network(&raw, 4, 4, false).unwrap();
        let bad_sha = "0".repeat(64);
        assert!(decode_blob_to_premul_rgba(&blob.bytes, &bad_sha).is_err());

        let upper_sha = blob.sha256.to_ascii_uppercase();
        if upper_sha != blob.sha256 {
            assert!(decode_blob_to_premul_rgba(&blob.bytes, &upper_sha).is_err());
        }

        let bogus = b"GIF89a\x01\x00\x01\x00";
        assert!(decode_blob_to_premul_rgba(bogus, &sha256_hex(bogus)).is_err());
    }

    #[test]
    fn moved_image_hits_raw_to_meta_cache_and_produces_tiny_json() {
        let store = BlobStore::default();
        let raw = solid_rgba(128, 128, 50, 100, 150, 255);
        let raw_b64 = BASE64_STANDARD.encode(&raw);

        let mut stroke1 = bitmap_stroke_json(&raw_b64, 128, 128, 0.0);
        let (meta1, _) = encode_and_cache_bitmap_value(&stroke1, &store).unwrap();
        store.mark_uploaded(&meta1.sha256);
        rewrite_image_as_blob(image_object_mut(&mut stroke1).unwrap(), &meta1);

        // Move image to x = 420.0; same raw pixels should hit raw_to_meta cache.
        let mut stroke2 = bitmap_stroke_json(&raw_b64, 128, 128, 420.0);
        let raw_key = RawMetaKey::new(&raw_b64, 128, 128, false);
        assert!(store.get_raw_meta(&raw_key).is_some());
        let (meta2, _) = encode_and_cache_bitmap_value(&stroke2, &store).unwrap();
        assert_eq!(meta1.sha256, meta2.sha256);
        rewrite_image_as_blob(image_object_mut(&mut stroke2).unwrap(), &meta2);

        let serialized = serde_json::to_vec(&stroke2).unwrap();
        assert!(
            serialized.len() < 1024,
            "blobified JSON should be tiny, got {} bytes",
            serialized.len()
        );
        assert!(has_blob_ref(&stroke2));
        assert!(!has_inline_bitmap_data(&stroke2));
    }

    #[test]
    fn preflight_size_check_respects_limit() {
        assert!(preflight_check_commit_size(MAX_STATE_BYTES, MAX_STATE_BYTES));
        assert!(!preflight_check_commit_size(
            MAX_STATE_BYTES + 1,
            MAX_STATE_BYTES
        ));
    }

    #[test]
    fn distinguishes_expired_room_404_from_missing_blob_route() {
        assert!(is_room_expired_404_body(b"Room not found or expired"));
        assert!(is_room_expired_404_body(b"{\"error\":\"room not found\"}"));
        assert!(!is_room_expired_404_body(b"404: Not Found"));
        assert!(!is_room_expired_404_body(b"<html>404 Not Found</html>"));
        assert!(!is_room_expired_404_body(b""));
    }

    #[test]
    fn bytes_cache_evicts_least_recently_used_entries() {
        assert_eq!(MAX_BYTES_CACHE_BYTES, 64 * 1024 * 1024);

        let mut cache = BlobStoreInner::default();
        cache.insert_bytes_with_limit("a".to_owned(), Arc::new(vec![1; 4]), 10);
        cache.insert_bytes_with_limit("b".to_owned(), Arc::new(vec![2; 4]), 10);
        assert_eq!(cache.bytes_cache_total, 8);

        // Touch `a` so `b` becomes the least recently used entry.
        assert!(cache.get_bytes("a").is_some());

        // Inserting `c` (4 bytes) exceeds 10 bytes, so `b` is evicted while `a` stays cached.
        cache.insert_bytes_with_limit("c".to_owned(), Arc::new(vec![3; 4]), 10);
        assert_eq!(cache.bytes_cache_total, 8);
        assert!(cache.get_bytes("a").is_some());
        assert!(cache.get_bytes("b").is_none());
        assert!(cache.get_bytes("c").is_some());

        // Entry larger than max_bytes is ignored without evicting existing entries.
        cache.insert_bytes_with_limit("huge".to_owned(), Arc::new(vec![9; 11]), 10);
        assert_eq!(cache.bytes_cache_total, 8);
        assert!(cache.get_bytes("a").is_some());
        assert!(cache.get_bytes("c").is_some());
        assert!(cache.get_bytes("huge").is_none());

        // Inserting a 7-byte entry evicts both `c` and `a` (since `c` was accessed before `a` above).
        cache.insert_bytes_with_limit("d".to_owned(), Arc::new(vec![4; 7]), 10);
        assert_eq!(cache.bytes_cache_total, 7);
        assert!(cache.get_bytes("a").is_none());
        assert!(cache.get_bytes("c").is_none());
        assert!(cache.get_bytes("d").is_some());
    }

    #[test]
    fn raw_to_meta_is_remembered_even_when_already_uploaded() {
        let store = BlobStore::default();
        let raw = solid_rgba(16, 16, 12, 34, 56, 255);
        let raw_b64 = BASE64_STANDARD.encode(&raw);
        let raw_key = RawMetaKey::new(&raw_b64, 16, 16, false);

        let stroke = bitmap_stroke_json(&raw_b64, 16, 16, 0.0);
        let (meta1, _) = encode_and_cache_bitmap_value(&stroke, &store).unwrap();
        store.mark_uploaded(&meta1.sha256);

        // Encoding again after mark_uploaded must keep raw_to_meta populated.
        let (meta2, _) = encode_and_cache_bitmap_value(&stroke, &store).unwrap();
        assert_eq!(meta1.sha256, meta2.sha256);
        assert!(store.get_raw_meta(&raw_key).is_some());
    }

    #[test]
    fn raw_to_meta_key_distinguishes_dimensions_and_pixel_format() {
        let store = BlobStore::default();
        // 4 pixels = 16 bytes -> valid as both 4x1 and 2x2, and both RGBA and BGRA.
        let raw = vec![220, 100, 20, 255, 220, 100, 20, 255, 220, 100, 20, 255, 220, 100, 20, 255];
        let raw_b64 = BASE64_STANDARD.encode(&raw);

        let stroke_4x1_rgba = bitmap_stroke_json(&raw_b64, 4, 1, 0.0);
        let stroke_2x2_rgba = bitmap_stroke_json(&raw_b64, 2, 2, 0.0);
        let mut stroke_4x1_bgra = bitmap_stroke_json(&raw_b64, 4, 1, 0.0);
        image_object_mut(&mut stroke_4x1_bgra).unwrap().insert(
            "memory_format".to_owned(),
            Value::String(PREMUL_BGRA_FORMAT.to_owned()),
        );

        let (m_4x1, _) = encode_and_cache_bitmap_value(&stroke_4x1_rgba, &store).unwrap();
        let (m_2x2, _) = encode_and_cache_bitmap_value(&stroke_2x2_rgba, &store).unwrap();
        let (m_bgra, _) = encode_and_cache_bitmap_value(&stroke_4x1_bgra, &store).unwrap();

        assert_eq!((m_4x1.pixel_width, m_4x1.pixel_height), (4, 1));
        assert_eq!((m_2x2.pixel_width, m_2x2.pixel_height), (2, 2));
        assert_ne!(m_4x1.sha256, m_2x2.sha256);
        assert_ne!(m_4x1.sha256, m_bgra.sha256);
    }

    #[test]
    fn raw_to_meta_and_uploaded_caches_evict_lru_entries() {
        assert_eq!(MAX_RAW_TO_META_ENTRIES, 512);
        assert_eq!(MAX_UPLOADED_ENTRIES, 2048);

        let mut inner = BlobStoreInner::default();
        let meta = |s: &str| BlobMeta {
            sha256: s.to_owned(),
            format: BlobFormat::Jpeg,
            pixel_width: 1,
            pixel_height: 1,
        };
        let k1 = RawMetaKey::new("img1", 1, 1, false);
        let k2 = RawMetaKey::new("img2", 1, 1, false);
        let k3 = RawMetaKey::new("img3", 1, 1, false);
        inner.insert_raw_meta_with_limit(k1, meta("m1"), 2);
        inner.insert_raw_meta_with_limit(k2, meta("m2"), 2);
        assert!(inner.get_raw_meta(&k1).is_some());
        inner.insert_raw_meta_with_limit(k3, meta("m3"), 2);
        assert!(inner.get_raw_meta(&k1).is_some());
        assert!(inner.get_raw_meta(&k2).is_none());
        assert!(inner.get_raw_meta(&k3).is_some());

        inner.mark_uploaded_with_limit("u1".to_owned(), 2);
        inner.mark_uploaded_with_limit("u2".to_owned(), 2);
        assert!(inner.is_uploaded("u1"));
        inner.mark_uploaded_with_limit("u3".to_owned(), 2);
        assert!(inner.is_uploaded("u1"));
        assert!(!inner.is_uploaded("u2"));
        assert!(inner.is_uploaded("u3"));
    }

    #[test]
    fn decode_bomb_limits_reject_oversized_png_headers() {
        assert_eq!(MAX_DECODE_DIM_PX, 8_192);
        assert_eq!(MAX_DECODE_RGBA_BYTES, 64 * 1024 * 1024);

        let make_png_header = |width: u32, height: u32| {
            let mut png = Vec::new();
            png.extend_from_slice(PNG_MAGIC);
            // IHDR length = 13
            png.extend_from_slice(&13u32.to_be_bytes());
            let mut ihdr = Vec::with_capacity(17);
            ihdr.extend_from_slice(b"IHDR");
            ihdr.extend_from_slice(&width.to_be_bytes());
            ihdr.extend_from_slice(&height.to_be_bytes());
            ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
            png.extend_from_slice(&ihdr);
            // Fake CRC (dimension reader may fail before or on CRC; either way decode must reject)
            png.extend_from_slice(&0u32.to_be_bytes());
            png
        };

        let too_wide = make_png_header(MAX_DECODE_DIM_PX + 1, 1);
        assert!(decode_blob_to_premul_rgba(&too_wide, &sha256_hex(&too_wide)).is_err());

        // 4097 * 4097 * 4 = 67_141_636 bytes > 64 MiB
        let too_many_bytes = make_png_header(4097, 4097);
        assert!(decode_blob_to_premul_rgba(&too_many_bytes, &sha256_hex(&too_many_bytes)).is_err());
    }

    #[test]
    fn opaque_fast_path_preserves_rgb_channel_order() {
        let mut raw = Vec::with_capacity(16 * 16 * 4);
        for _ in 0..(16 * 16) {
            raw.extend_from_slice(&[210, 40, 15, 255]);
        }
        let blob = encode_image_for_network(&raw, 16, 16, false).unwrap();
        assert_eq!(blob.format, BlobFormat::Jpeg);
        let (decoded, w, h) = decode_blob_to_premul_rgba(&blob.bytes, &blob.sha256).unwrap();
        assert_eq!((w, h), (16, 16));
        assert!((decoded[0] as i16 - 210).abs() <= 8);
        assert!((decoded[1] as i16 - 40).abs() <= 8);
        assert!((decoded[2] as i16 - 15).abs() <= 8);
        assert_eq!(decoded[3], 255);
    }
}
