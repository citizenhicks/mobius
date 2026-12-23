use crate::SessionId;
use std::io::Cursor;
use std::sync::Arc;

use image::metadata::Orientation;
use image::{AnimationDecoder, ImageDecoder, ImageFormat, ImageReader};

use super::{SessionFileOrigin, SessionFileStore};
use crate::protocol::{ImageDetail, ImageReference, ImageRendition, SessionFileReference};
use crate::{Error, Result};

const MAX_PIXELS: u64 = 40_000_000;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

crate::embedded_config! {
    copy;
    /// Model presentation dimensions, independent of encoded request admission.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ImagePresentation {
        /// Longest permitted image side.
        pub max_dimension: u32,
        /// Maximum number of 32 by 32 pixel patches.
        pub max_patches: u32,
    }
    defaults = include_str!("images.toml");
}

impl ImagePresentation {
    /// Whether these pixels fit without resizing.
    #[must_use]
    pub fn fits(self, width: u32, height: u32) -> bool {
        width > 0
            && height > 0
            && width.max(height) <= self.max_dimension
            && u64::from(width.div_ceil(32)) * u64::from(height.div_ceil(32))
                <= u64::from(self.max_patches)
    }

    /// Fits both limits, preserving aspect ratio to pixel rounding without enlargement.
    #[must_use]
    pub fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        if self.fits(width, height) {
            return (width, height);
        }
        // Integer search avoids rounding a patch grid back over its budget.
        let longest = width.max(height).max(1);
        let scaled = |side: u32| {
            (
                u32::try_from((u64::from(width) * u64::from(side) / u64::from(longest)).max(1))
                    .unwrap_or_else(|_| width.max(1)),
                u32::try_from((u64::from(height) * u64::from(side) / u64::from(longest)).max(1))
                    .unwrap_or_else(|_| height.max(1)),
            )
        };
        let (mut low, mut high) = (1, longest.min(self.max_dimension).max(1));
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let (w, h) = scaled(mid);
            if self.fits(w, h) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        scaled(low)
    }
}

impl SessionFileStore {
    /// Sets model presentation policy for this store.
    /// # Errors
    /// Rejects zero or decoder-exceeding dimensions and patch budgets.
    pub fn image_presentation(mut self, policy: ImagePresentation) -> Result<Self> {
        if policy.max_dimension == 0 || policy.max_dimension > 16_384 || policy.max_patches == 0 {
            return Err(Error::Invalid("invalid image presentation limits".into()));
        }
        self.image_policy = policy;
        Ok(self)
    }

    /// Resolves or creates model pixels without changing the original observation.
    /// # Errors
    /// Returns authorization, decoding, or storage errors.
    pub async fn prepare_image(
        &self,
        session_id: &SessionId,
        image: &ImageReference,
    ) -> Result<ImageRendition> {
        let record = self.resolve_image(session_id, image).await?;
        let policy = self.image_policy;
        let key = format!(
            "{}-{}-{}-v4",
            record.content_hash, policy.max_dimension, policy.max_patches
        );
        let (source_width, source_height) = oriented_dimensions(
            image.width,
            image.height,
            record.image_orientation.unwrap_or(1),
        );
        let (width, height) = policy.dimensions(source_width, source_height);
        if record.image_rendition_key.as_deref() == Some(key.as_str()) {
            return Ok(ImageRendition {
                file: record.file,
                width,
                height,
            });
        }
        if let Some(rendition) = &image.rendition
            && let Some(rendition) = self
                .resolve_rendition(session_id, rendition, &key, [width, height])
                .await?
        {
            return Ok(rendition);
        }
        // Check cached renditions briefly under the lock, then release it during CPU decode/resize.
        {
            let _preparation = self.state.renditions.lock().await;
            if let Some(cached) = self
                .cached_rendition(session_id, &key, width, height)
                .await?
            {
                return Ok(cached);
            }
        }
        // Blocking image work retains its semaphore permit even when the async caller is cancelled.
        let permit = Arc::clone(&self.state.image_work)
            .acquire_owned()
            .await
            .map_err(|error| Error::Tool(format!("image preparation unavailable: {error}")))?;
        let bytes = self.read_file(session_id, &image.file).await?;
        let prepared = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            prepare_pixels(&bytes, width, height)
        })
        .await
        .map_err(|error| Error::Tool(format!("image preparation failed: {error}")))??;
        let _preparation = self.state.renditions.lock().await;
        if let Some(cached) = self
            .cached_rendition(session_id, &key, width, height)
            .await?
        {
            return Ok(cached);
        }
        let Some((bytes, media_type)) = prepared else {
            self.remember_image_preparation(
                session_id,
                &image.file,
                [image.width, image.height],
                record.image_orientation.unwrap_or(1),
                Some(key),
            )
            .await?;
            return Ok(ImageRendition {
                file: record.file,
                width,
                height,
            });
        };
        let size = u64::try_from(bytes.len())
            .map_err(|error| Error::Tool(format!("image rendition size overflow: {error}")))?;
        let mut pending = self
            .begin(
                session_id,
                "model-rendition".into(),
                size,
                media_type.into(),
                SessionFileOrigin::Observation,
                false,
            )
            .await?;
        pending.record.image_rendition_key = Some(key);
        pending.record.image_dimensions = Some([width, height]);
        pending.record.image_orientation = Some(1);
        let file = pending.complete_bytes(&bytes).await?;
        Ok(ImageRendition {
            file,
            width,
            height,
        })
    }

    async fn cached_rendition(
        &self,
        session_id: &SessionId,
        key: &str,
        width: u32,
        height: u32,
    ) -> Result<Option<ImageRendition>> {
        let Some(record) = super::list_completed(&self.session_dir(session_id), &self.blob_dir())
            .await?
            .into_iter()
            .map(|completed| completed.record)
            .find(|record| {
                record.origin == SessionFileOrigin::Observation
                    && record.image_rendition_key.as_deref() == Some(key)
            })
        else {
            return Ok(None);
        };
        if model_dimensions(&record) != Some((width, height)) {
            return Err(Error::Tool(
                "invalid cached image rendition dimensions".into(),
            ));
        }
        Ok(Some(ImageRendition {
            file: record.file,
            width,
            height,
        }))
    }

    async fn resolve_image(
        &self,
        session_id: &SessionId,
        image: &ImageReference,
    ) -> Result<super::StoredSessionFile> {
        let (mut record, path) = self.resolve(session_id, &image.file.id).await?;
        if record.file != image.file {
            return Err(Error::Tool("image reference metadata mismatch".into()));
        }
        let dimensions = if let (Some(dimensions), Some(_)) =
            (record.image_dimensions, record.image_orientation)
        {
            dimensions
        } else {
            let bytes = tokio::fs::read(path).await?;
            let (_, media_type, width, height, orientation) =
                validated_image(bytes, &self.state.image_work).await?;
            if media_type != image.file.media_type {
                return Err(Error::Tool("image reference media type mismatch".into()));
            }
            self.remember_image_preparation(
                session_id,
                &image.file,
                [width, height],
                orientation,
                None,
            )
            .await?;
            record.image_dimensions = Some([width, height]);
            record.image_orientation = Some(orientation);
            [width, height]
        };
        if dimensions != [image.width, image.height] {
            return Err(Error::Tool("image reference dimensions mismatch".into()));
        }
        Ok(record)
    }

    async fn resolve_rendition(
        &self,
        session_id: &SessionId,
        rendition: &ImageRendition,
        key: &str,
        [width, height]: [u32; 2],
    ) -> Result<Option<ImageRendition>> {
        if self.file_is_missing(session_id, &rendition.file.id).await? {
            return Ok(None);
        }
        let (record, _) = self.resolve(session_id, &rendition.file.id).await?;
        if record.file != rendition.file {
            return Err(Error::Tool("invalid image rendition".into()));
        }
        if record.image_rendition_key.as_deref() != Some(key) {
            return Ok(None);
        }
        if (rendition.width, rendition.height) != (width, height)
            || model_dimensions(&record) != Some((width, height))
        {
            return Err(Error::Tool("invalid image rendition dimensions".into()));
        }
        Ok(Some(ImageRendition {
            file: record.file,
            width,
            height,
        }))
    }

    async fn remember_image_preparation(
        &self,
        session_id: &SessionId,
        file: &SessionFileReference,
        dimensions: [u32; 2],
        orientation: u8,
        key: Option<String>,
    ) -> Result<()> {
        let _commit = self.state.commits.lock().await;
        let (mut record, _) = self.resolve(session_id, &file.id).await?;
        if record.file != *file
            || record
                .image_dimensions
                .is_some_and(|stored| stored != dimensions)
            || record
                .image_orientation
                .is_some_and(|stored| stored != orientation)
        {
            return Err(Error::Tool("image reference metadata mismatch".into()));
        }
        record.image_dimensions = Some(dimensions);
        record.image_orientation = Some(orientation);
        if let Some(key) = key {
            record.image_rendition_key = Some(key);
        }
        super::storage::replace_metadata(&self.session_dir(session_id).join(&file.id), &record)
            .await
    }

    /// Reads and validates an owned image without creating another stored reference.
    /// # Errors
    ///
    /// Returns an error if the file is unauthorized, malformed, or not an image.
    pub async fn read_image(
        &self,
        session_id: &SessionId,
        file: &SessionFileReference,
    ) -> Result<Vec<u8>> {
        let bytes = self.read_file(session_id, file).await?;
        let (bytes, _, _, _) = self.validate_stored_image(file, bytes).await?;
        Ok(bytes)
    }

    async fn validate_stored_image(
        &self,
        file: &SessionFileReference,
        bytes: Vec<u8>,
    ) -> Result<(Vec<u8>, u32, u32, u8)> {
        let (bytes, media_type, width, height, orientation) =
            validated_image(bytes, &self.state.image_work).await?;
        if file.media_type != media_type {
            return Err(Error::Tool(
                "stored file media type does not match the image".into(),
            ));
        }
        Ok((bytes, width, height, orientation))
    }

    /// Reopens an owned image and retains its bytes independently of an upload.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn inspect_image(
        &self,
        session_id: &SessionId,
        file: &SessionFileReference,
        detail: ImageDetail,
    ) -> Result<ImageReference> {
        let bytes = self.read_file(session_id, file).await?;
        self.inspect_bytes(session_id, file, bytes, detail).await
    }

    /// Inspects a stored image by its opaque file ID, resolving the reference once.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn inspect_image_id(
        &self,
        session_id: &SessionId,
        file_id: &str,
        detail: ImageDetail,
    ) -> Result<ImageReference> {
        let (record, path) = self.resolve(session_id, file_id).await?;
        let bytes = tokio::fs::read(path).await?;
        self.inspect_bytes(session_id, &record.file, bytes, detail)
            .await
    }

    async fn inspect_bytes(
        &self,
        session_id: &SessionId,
        file: &SessionFileReference,
        bytes: Vec<u8>,
        detail: ImageDetail,
    ) -> Result<ImageReference> {
        let (_, width, height, orientation) = self.validate_stored_image(file, bytes).await?;
        let file = self
            .retain_reference(session_id, session_id, file, SessionFileOrigin::Observation)
            .await?;
        self.remember_image_preparation(session_id, &file, [width, height], orientation, None)
            .await?;
        let mut image = ImageReference {
            file,
            width,
            height,
            detail,
            rendition: None,
        };
        image.rendition = Some(self.prepare_image(session_id, &image).await?);
        Ok(image)
    }

    /// Publishes owned stored bytes without copying or re-encoding them.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn publish_reference(
        &self,
        session_id: &SessionId,
        file: &SessionFileReference,
    ) -> Result<SessionFileReference> {
        self.retain_reference(session_id, session_id, file, SessionFileOrigin::Artifact)
            .await
    }

    /// Grants a trusted fork access to an exact parent file, preserving its ID.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn grant_file(
        &self,
        parent: &SessionId,
        child: &SessionId,
        file: &SessionFileReference,
    ) -> Result<SessionFileReference> {
        self.retain_reference(parent, child, file, SessionFileOrigin::Observation)
            .await
    }

    async fn retain_reference(
        &self,
        source: &SessionId,
        target: &SessionId,
        file: &SessionFileReference,
        origin: SessionFileOrigin,
    ) -> Result<SessionFileReference> {
        self.ensure_initialized().await?;
        let _commit = self.state.commits.lock().await;
        let (mut record, _) = self.resolve(source, &file.id).await?;
        if record.file != *file {
            return Err(Error::Tool("stored reference metadata mismatch".into()));
        }
        if source == target && record.origin == origin {
            return Ok(record.file);
        }
        if source == target {
            record.file.id = uuid::Uuid::new_v4().to_string();
        }
        let session_dir = self.session_dir(target);
        super::ensure_private_dir(&session_dir).await?;
        let directory = session_dir.join(&record.file.id);
        if tokio::fs::symlink_metadata(&directory).await.is_ok() {
            let (existing, _) = self.resolve(target, &record.file.id).await?;
            if existing.file == record.file && existing.content_hash == record.content_hash {
                return Ok(existing.file);
            }
            return Err(Error::Tool(
                "fork file ID conflicts with an existing file".into(),
            ));
        }
        let completed = super::list_completed(&session_dir, &self.blob_dir()).await?;
        let _reservation = self.reserve_session(target, file.size, &completed)?;
        record.origin = origin;
        let staging = session_dir.join(format!(".{}-partial", record.file.id));
        super::create_private_dir(&staging).await?;
        super::save_metadata(&staging, &record).await?;
        tokio::fs::rename(&staging, directory).await?;
        Ok(record.file)
    }

    /// Validates and records an immutable image without publishing an artifact.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn ingest_image(
        &self,
        session_id: &SessionId,
        name: String,
        bytes: Vec<u8>,
        detail: ImageDetail,
    ) -> Result<ImageReference> {
        self.ingest_observation(session_id, name, bytes, detail, false)
            .await
    }

    /// Records a coordinate-sensitive capture only if its pixels already fit presentation limits.
    /// # Errors
    /// Rejects oversized captures before any resizing or storage.
    pub async fn ingest_screenshot(
        &self,
        session_id: &SessionId,
        name: String,
        bytes: Vec<u8>,
        detail: ImageDetail,
    ) -> Result<ImageReference> {
        self.ingest_observation(session_id, name, bytes, detail, true)
            .await
    }

    async fn ingest_observation(
        &self,
        session_id: &SessionId,
        name: String,
        bytes: Vec<u8>,
        detail: ImageDetail,
        coordinates: bool,
    ) -> Result<ImageReference> {
        let image @ (_, _, width, height, _) =
            validated_image(bytes, &self.state.image_work).await?;
        if coordinates && !self.image_policy.fits(width, height) {
            return Err(Error::Tool("computer capture exceeds presentation dimensions; reduce the viewport or capture size to preserve click coordinates".into()));
        }
        self.store_image(
            session_id,
            name,
            image,
            detail,
            SessionFileOrigin::Observation,
        )
        .await
    }

    /// Validates and publishes one image directly as an agent artifact with its dimensions.
    /// # Errors
    ///
    /// Returns an error if the image is malformed, mislabeled, or cannot be stored.
    pub async fn publish_image(
        &self,
        session_id: &SessionId,
        name: String,
        declared_media_type: &str,
        bytes: Vec<u8>,
    ) -> Result<ImageReference> {
        let image @ (_, media_type, _, _, _) =
            validated_image(bytes, &self.state.image_work).await?;
        if declared_media_type != media_type {
            return Err(Error::Tool(
                "generated image media type does not match its bytes".into(),
            ));
        }
        self.store_image(
            session_id,
            name,
            image,
            ImageDetail::Auto,
            SessionFileOrigin::Artifact,
        )
        .await
    }

    async fn store_image(
        &self,
        session_id: &SessionId,
        name: String,
        (bytes, media_type, width, height, orientation): (Vec<u8>, &'static str, u32, u32, u8),
        detail: ImageDetail,
        origin: SessionFileOrigin,
    ) -> Result<ImageReference> {
        let size = u64::try_from(bytes.len())
            .map_err(|error| Error::Tool(format!("image file size overflow: {error}")))?;
        let mut pending = self
            .begin(
                session_id,
                name,
                size,
                media_type.into(),
                origin,
                origin == SessionFileOrigin::Artifact,
            )
            .await?;
        pending.record.image_dimensions = Some([width, height]);
        pending.record.image_orientation = Some(orientation);
        let mut image = ImageReference {
            file: pending.complete_bytes(&bytes).await?,
            width,
            height,
            detail,
            rendition: None,
        };
        image.rendition = Some(self.prepare_image(session_id, &image).await?);
        Ok(image)
    }

    /// Reads an exact file reference authorized by the owning session.
    /// # Errors
    ///
    /// Returns an error if the resource cannot be read, decoded, or validated.
    pub async fn read_file(
        &self,
        session_id: &SessionId,
        file: &SessionFileReference,
    ) -> Result<Vec<u8>> {
        let (record, path) = self.resolve(session_id, &file.id).await?;
        if record.file != *file {
            return Err(Error::Tool(
                "session file metadata does not match the stored file".into(),
            ));
        }
        Ok(tokio::fs::read(path).await?)
    }

    /// Returns an `ImageReference` for an already-ingested image without re-decoding its bytes.
    /// Falls back to full validation only if stored dimensions are absent.
    /// # Errors
    /// Returns authorization, decoding, or storage errors.
    pub async fn stored_image_reference(
        &self,
        session_id: &SessionId,
        file_id: &str,
        detail: ImageDetail,
    ) -> Result<ImageReference> {
        let (record, _) = self.resolve(session_id, file_id).await?;
        let Some([width, height]) = record.image_dimensions else {
            return self.inspect_image_id(session_id, file_id, detail).await;
        };
        let mut image = ImageReference {
            file: record.file,
            width,
            height,
            detail,
            rendition: None,
        };
        image.rendition = Some(self.prepare_image(session_id, &image).await?);
        Ok(image)
    }

    /// Resolves an opaque file ID inside the authorized session.
    /// # Errors
    ///
    /// Returns an error if validation or an operation required by this function fails.
    pub async fn file_reference(
        &self,
        session_id: &SessionId,
        file_id: &str,
    ) -> Result<SessionFileReference> {
        Ok(self.resolve(session_id, file_id).await?.0.file)
    }
}

fn prepare_pixels(
    bytes: &[u8],
    width: u32,
    height: u32,
) -> Result<Option<(Vec<u8>, &'static str)>> {
    let (source_type, mut decoded, orientation) = decode_image(bytes)?;
    let opaque = opaque_pixels(&decoded);
    decoded.apply_orientation(orientation);
    let resized = (decoded.width(), decoded.height()) != (width, height);
    if !opaque && source_type == "image/png" && !resized && orientation == Orientation::NoTransforms
    {
        return Ok(None);
    }
    let prepared = if resized {
        decoded.resize_exact(width, height, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let (format, media_type) = if opaque {
        (ImageFormat::Jpeg, "image/jpeg")
    } else {
        (ImageFormat::Png, "image/png")
    };
    let encoded = encode_pixels(&prepared, format)?;
    Ok((encoded.as_slice() != bytes).then_some((encoded, media_type)))
}

fn encode_pixels(image: &image::DynamicImage, format: ImageFormat) -> Result<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    if format == ImageFormat::Jpeg {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 85)
            .encode_image(image)
            .map_err(image_error)?;
    } else {
        image.write_to(&mut output, format).map_err(image_error)?;
    }
    Ok(output.into_inner())
}

fn opaque_pixels(image: &image::DynamicImage) -> bool {
    // Inspect native alpha precision; converting 16-bit alpha to 8-bit can hide transparency.
    match image {
        image::DynamicImage::ImageLumaA8(pixels) => {
            pixels.pixels().all(|pixel| pixel.0[1] == u8::MAX)
        }
        image::DynamicImage::ImageRgba8(pixels) => {
            pixels.pixels().all(|pixel| pixel.0[3] == u8::MAX)
        }
        image::DynamicImage::ImageLumaA16(pixels) => {
            pixels.pixels().all(|pixel| pixel.0[1] == u16::MAX)
        }
        image::DynamicImage::ImageRgba16(pixels) => {
            pixels.pixels().all(|pixel| pixel.0[3] == u16::MAX)
        }
        _ => !image.color().has_alpha(),
    }
}

async fn validated_image(
    bytes: Vec<u8>,
    work: &Arc<tokio::sync::Semaphore>,
) -> Result<(Vec<u8>, &'static str, u32, u32, u8)> {
    // Blocking decoding retains its semaphore permit even when the async caller is cancelled.
    let permit = Arc::clone(work)
        .acquire_owned()
        .await
        .map_err(|error| Error::Tool(format!("image decoder unavailable: {error}")))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let (media_type, width, height, orientation) = validate_image(&bytes)?;
        Ok::<_, Error>((bytes, media_type, width, height, orientation))
    })
    .await
    .map_err(|error| Error::Tool(format!("image decoder failed: {error}")))?
}

/// Retains referenced files before a trusted fork; text-only forks need no file store.
/// # Errors
///
/// Returns an error if validation or an operation required by this function fails.
pub async fn grant_context<T: std::borrow::Borrow<serde_json::Value> + Sync>(
    files: Option<&SessionFileStore>,
    parent: &SessionId,
    child: &SessionId,
    input: &[T],
) -> Result<()> {
    for item in input {
        for part in crate::protocol::content_parts(item.borrow())
            .into_iter()
            .flatten()
        {
            let kind = part.get("type").and_then(serde_json::Value::as_str);
            if !matches!(kind, Some("input_image" | "file")) {
                continue;
            }
            let files = files.ok_or_else(|| {
                Error::Internal("forking media requires session file storage".into())
            })?;
            if kind == Some("input_image") {
                let image = part.get("image").ok_or_else(|| {
                    Error::Internal("forked observation requires an image reference".into())
                })?;
                let image: ImageReference = serde::Deserialize::deserialize(image)?;
                files.grant_file(parent, child, &image.file).await?;
                let rendition = files.prepare_image(parent, &image).await?;
                files.grant_file(parent, child, &rendition.file).await?;
            } else {
                let file = part.get("file").ok_or_else(|| {
                    Error::Internal("forked observation requires a file reference".into())
                })?;
                files
                    .grant_file(parent, child, &serde::Deserialize::deserialize(file)?)
                    .await?;
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_image(bytes: &[u8]) -> Result<(&'static str, u32, u32, u8)> {
    let (media_type, decoded, orientation) = decode_image(bytes)?;
    Ok((
        media_type,
        decoded.width(),
        decoded.height(),
        orientation.to_exif(),
    ))
}

fn oriented_dimensions(width: u32, height: u32, orientation: u8) -> (u32, u32) {
    if (5..=8).contains(&orientation) {
        (height, width)
    } else {
        (width, height)
    }
}

fn model_dimensions(record: &super::StoredSessionFile) -> Option<(u32, u32)> {
    record.image_dimensions.map(|[width, height]| {
        oriented_dimensions(width, height, record.image_orientation.unwrap_or(1))
    })
}

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

pub(super) fn validate_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0
        || height == 0
        || width.max(height) > 16_384
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(Error::Tool("image exceeds the decoded pixel limit".into()));
    }
    Ok(())
}

pub(super) fn validate_image_media_type(media_type: &str) -> Result<()> {
    match media_type {
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => Ok(()),
        _ => Err(Error::Tool(format!(
            "Unsupported image format ({media_type}). Send a still JPEG, PNG, WebP, or GIF."
        ))),
    }
}

fn decode_png(bytes: &[u8]) -> Result<(image::DynamicImage, Orientation)> {
    let mut decoder =
        image::codecs::png::PngDecoder::with_limits(Cursor::new(bytes), decode_limits())
            .map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height)?;
    if decoder.is_apng().map_err(image_error)? {
        return Err(Error::Tool("animated PNG images are not supported".into()));
    }
    let orientation = decoder.orientation().map_err(image_error)?;
    let decoded = image::DynamicImage::from_decoder(decoder).map_err(image_error)?;
    Ok((decoded, orientation))
}

fn decode_gif(bytes: &[u8]) -> Result<(image::DynamicImage, Orientation)> {
    let mut decoder =
        image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).map_err(image_error)?;
    decoder.set_limits(decode_limits()).map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height)?;
    let orientation = decoder.orientation().map_err(image_error)?;
    let mut frames = decoder.into_frames();
    let first = frames
        .next()
        .transpose()
        .map_err(image_error)?
        .ok_or_else(|| Error::Tool("GIF image contains no frames".into()))?;
    if frames.next().transpose().map_err(image_error)?.is_some() {
        return Err(Error::Tool("animated GIF images are not supported".into()));
    }
    Ok((
        image::DynamicImage::ImageRgba8(first.into_buffer()),
        orientation,
    ))
}

fn decode_webp(bytes: &[u8]) -> Result<(image::DynamicImage, Orientation)> {
    let mut decoder =
        image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).map_err(image_error)?;
    decoder.set_limits(decode_limits()).map_err(image_error)?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height)?;
    if decoder.has_animation() {
        return Err(Error::Tool("animated WebP images are not supported".into()));
    }
    let orientation = decoder.orientation().map_err(image_error)?;
    let decoded = image::DynamicImage::from_decoder(decoder).map_err(image_error)?;
    Ok((decoded, orientation))
}

fn decode_image(bytes: &[u8]) -> Result<(&'static str, image::DynamicImage, Orientation)> {
    let format = image::guess_format(bytes).map_err(image_error)?;
    let media_type = format.to_mime_type();
    validate_image_media_type(media_type)?;
    let (decoded, orientation) = match format {
        ImageFormat::Png => decode_png(bytes)?,
        ImageFormat::Gif => decode_gif(bytes)?,
        ImageFormat::WebP => decode_webp(bytes)?,
        _ => {
            let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
            reader.limits(decode_limits());
            let mut decoder = reader.into_decoder().map_err(image_error)?;
            let (width, height) = decoder.dimensions();
            validate_dimensions(width, height)?;
            let orientation = decoder.orientation().map_err(image_error)?;
            let decoded = image::DynamicImage::from_decoder(decoder).map_err(image_error)?;
            (decoded, orientation)
        }
    };
    Ok((media_type, decoded, orientation))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "a map_err adaptor receives the error by value"
)]
fn image_error(error: image::ImageError) -> Error {
    Error::Tool(format!("invalid or unsupported image: {error}"))
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    #[test]
    fn png_transparency_survives_jpeg_selection_at_native_alpha_precision() {
        for alpha in [u16::MAX - 1, u16::MAX / 2, 0] {
            let pixels = image::ImageBuffer::from_pixel(
                32,
                32,
                image::Rgba([10000_u16, 20000, 30000, alpha]),
            );
            let mut png = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba16(pixels)
                .write_to(&mut png, ImageFormat::Png)
                .expect("PNG");
            let original = png.into_inner();
            assert!(
                prepare_pixels(&original, 32, 32)
                    .expect("prepare")
                    .is_none()
            );
            let (resized, media_type) = prepare_pixels(&original, 16, 16)
                .expect("resize transparent pixels")
                .expect("PNG rendition");
            assert_eq!(media_type, "image/png");
            assert_eq!(
                image::load_from_memory(&resized)
                    .expect("decode PNG")
                    .to_rgba16()
                    .get_pixel(0, 0)
                    .0[3],
                alpha
            );
        }
        let pixels = image::DynamicImage::new_rgb8(32, 32);
        let png = encode_pixels(&pixels, ImageFormat::Png).expect("small PNG");
        let (prepared, media_type) = prepare_pixels(&png, 32, 32)
            .expect("prepare opaque PNG")
            .expect("JPEG rendition even for small images");
        assert_eq!(media_type, "image/jpeg");
        assert_eq!(
            image::guess_format(&prepared).expect("format"),
            ImageFormat::Jpeg
        );
    }

    #[tokio::test]
    async fn preparation_rejects_claimed_dimensions_before_reusing_cached_pixels() {
        let id = SessionId::new("session").unwrap();
        let child = SessionId::new("child").unwrap();
        let state = tempfile::tempdir().expect("state");
        let store = SessionFileStore::new(state.path(), None)
            .image_presentation(ImagePresentation {
                max_dimension: 64,
                max_patches: 2,
            })
            .expect("policy");
        let bytes =
            encode_pixels(&image::DynamicImage::new_rgb8(256, 128), ImageFormat::Png).expect("PNG");
        let mut image = store
            .ingest_image(&id, "image.png".into(), bytes, ImageDetail::High)
            .await
            .expect("image");
        image.width = 1;
        assert!(store.prepare_image(&id, &image).await.is_err());
        image.width = 256;
        image.rendition.as_mut().expect("rendition").width = 1;
        assert!(store.prepare_image(&id, &image).await.is_err());
        image.rendition.as_mut().expect("rendition").width = 64;
        let old_id = image.rendition.as_ref().expect("rendition").file.id.clone();
        store
            .prepare_delete_sessions(
                std::slice::from_ref(&id),
                super::super::SessionFileSelection::Ids(vec![old_id.clone()]),
            )
            .await
            .expect("prepare purge")
            .delete()
            .await
            .expect("purge rendition");
        let regenerated = store
            .prepare_image(&id, &image)
            .await
            .expect("rebuild purged rendition");
        assert_ne!(regenerated.file.id, old_id);
        assert_eq!(
            store
                .prepare_image(&id, &image)
                .await
                .expect("reuse regenerated"),
            regenerated
        );
        let input =
            [serde_json::json!({"role":"user", "content":[{"type":"input_image", "image":image}]})];
        grant_context(Some(&store), &id, &child, &input)
            .await
            .expect("fork repairs the historical rendition pointer");
        assert_eq!(
            store
                .prepare_image(&child, &image)
                .await
                .expect("child retains the current rendition"),
            regenerated
        );
        assert!(
            grant_context(
                Some(&store),
                &SessionId::new("stranger").unwrap(),
                &SessionId::new("other").unwrap(),
                &input
            )
            .await
            .is_err()
        );
        let (record, _) = store
            .resolve(&id, &regenerated.file.id)
            .await
            .expect("record");
        std::fs::write(store.blob_path(&record.content_hash), b"tampered").expect("tamper blob");
        image.rendition = Some(regenerated);
        assert!(store.prepare_image(&id, &image).await.is_err());
        let (original, _) = store.resolve(&id, &image.file.id).await.expect("original");
        std::fs::write(
            store.blob_path(&original.content_hash),
            b"tampered original",
        )
        .expect("tamper original");
        assert!(
            grant_context(
                Some(&store),
                &id,
                &SessionId::new("corrupt").unwrap(),
                &input
            )
            .await
            .is_err()
        );
    }
}
