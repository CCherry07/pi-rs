#![allow(dead_code)]

use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::stream::{self, StreamExt};
use pi_plugin::channel::{ChannelDeliveryError, InboundAttachment, OutboundAttachment};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderMap};
use reqwest::multipart::{Form, Part};
use serde_json::Value;
use url::Url;
use uuid::Uuid;

use crate::FeishuOptions;
use crate::auth::{FeishuApiError, FeishuAuthClient, parse_retry_after_ms};

/// Hard cap on inbound attachments processed per message.
pub(crate) const MAX_ATTACHMENTS_PER_MESSAGE: usize = 8;
/// Feishu error code returned for unsupported resource downloads (e.g., emoticons / merge_forward).
pub(crate) const FEISHU_CODE_UNSUPPORTED_RESOURCE: i64 = 234_043;
/// Feishu platform limit for outbound image upload (`POST /open-apis/im/v1/images`).
pub(crate) const MAX_OUTBOUND_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Feishu platform limit for outbound file upload (`POST /open-apis/im/v1/files`).
pub(crate) const MAX_OUTBOUND_FILE_BYTES: u64 = 30 * 1024 * 1024;

const MAX_CONCURRENT_RESOURCE_DOWNLOADS: usize = 4;
const MAX_ERROR_BODY_READ_BYTES: usize = 64 * 1024;
const MAX_JSON_ERROR_ENVELOPE_BYTES: usize = 8 * 1024;
const MAX_MESSAGE_ID_BYTES: usize = 120;
const MAX_FILENAME_BYTES: usize = 180;
const MAX_PRESERVED_EXT_BYTES: usize = 24;
const MS_PER_DAY: u64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InboundResourceKind {
    Image,
    File,
}

impl InboundResourceKind {
    fn query_type(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboundResourceSpec {
    pub kind: InboundResourceKind,
    pub file_key: String,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DownloadBatchResult {
    pub attachments: Vec<InboundAttachment>,
    pub notes: Vec<String>,
}

/// Manages local `0700`/`0600` inbound attachment staging, 7-day TTL GC, and outbound multipart uploads.
#[derive(Debug, Clone)]
pub(crate) struct FeishuAttachmentStore {
    root_dir: PathBuf,
    max_image_bytes: u64,
    max_file_bytes: u64,
    retention_days: u64,
}

enum ResourceFetchOutcome {
    Bytes {
        bytes: Vec<u8>,
        content_type: Option<String>,
    },
    TooLarge {
        actual: Option<u64>,
        limit: u64,
    },
    Empty,
}

enum SingleDownloadResult {
    Saved(InboundAttachment),
    Note(String),
}

impl FeishuAttachmentStore {
    /// Constructs an attachment store rooted directly at `root_dir`
    /// (typically resolved via [`FeishuOptions::resolve_attachment_dir`]).
    pub(crate) fn new(
        root_dir: PathBuf,
        max_image_bytes: u64,
        max_file_bytes: u64,
        retention_days: u64,
    ) -> Self {
        Self {
            root_dir,
            max_image_bytes,
            max_file_bytes,
            retention_days,
        }
    }

    pub(crate) fn from_options(options: &FeishuOptions) -> Self {
        Self::new(
            options.resolve_attachment_dir(),
            options.max_inbound_image_bytes,
            options.max_inbound_file_bytes,
            options.attachment_retention_days,
        )
    }

    pub(crate) fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Concurrently downloads up to [`MAX_ATTACHMENTS_PER_MESSAGE`] resources into
    /// `<root_dir>/<sanitized_message_id>/` (`0700` dir, `0600` files), preserving input order.
    pub(crate) async fn download_message_resources(
        &self,
        auth: &FeishuAuthClient,
        message_id: &str,
        specs: &[InboundResourceSpec],
    ) -> DownloadBatchResult {
        if specs.is_empty() {
            return DownloadBatchResult::default();
        }

        let overflow = specs.len().saturating_sub(MAX_ATTACHMENTS_PER_MESSAGE);
        let limited_specs = &specs[..specs.len().min(MAX_ATTACHMENTS_PER_MESSAGE)];

        let safe_msg_dir_name = sanitize_message_id_segment(message_id);
        let msg_dir = self.root_dir.join(&safe_msg_dir_name);
        debug_assert_eq!(msg_dir.parent(), Some(self.root_dir.as_path()));

        let claimed_names = Arc::new(Mutex::new(HashSet::<String>::new()));

        let mut indexed_results: Vec<(usize, SingleDownloadResult)> =
            stream::iter(limited_specs.iter().cloned().enumerate())
                .map(|(index, spec)| {
                    let store = self.clone();
                    let auth = auth.clone();
                    let raw_message_id = message_id.to_owned();
                    let msg_dir = msg_dir.clone();
                    let claimed_names = Arc::clone(&claimed_names);
                    async move {
                        let outcome = store
                            .download_single_resource(
                                &auth,
                                &raw_message_id,
                                &msg_dir,
                                index,
                                &spec,
                                &claimed_names,
                            )
                            .await;
                        (index, outcome)
                    }
                })
                .buffer_unordered(MAX_CONCURRENT_RESOURCE_DOWNLOADS)
                .collect()
                .await;

        indexed_results.sort_by_key(|(index, _)| *index);

        let mut batch = DownloadBatchResult::default();
        for (_, item) in indexed_results {
            match item {
                SingleDownloadResult::Saved(attachment) => batch.attachments.push(attachment),
                SingleDownloadResult::Note(note) => batch.notes.push(note),
            }
        }
        if overflow > 0 {
            batch.notes.push(format!(
                "[{overflow} additional attachment(s) skipped: limit is {MAX_ATTACHMENTS_PER_MESSAGE} per message]"
            ));
        }

        batch
    }

    async fn download_single_resource(
        &self,
        auth: &FeishuAuthClient,
        raw_message_id: &str,
        msg_dir: &Path,
        index: usize,
        spec: &InboundResourceSpec,
        claimed_names: &Arc<Mutex<HashSet<String>>>,
    ) -> SingleDownloadResult {
        let file_key = spec.file_key.trim();
        let display_label = spec
            .file_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(if file_key.is_empty() {
                spec.kind.label()
            } else {
                file_key
            });

        if file_key.is_empty() {
            return SingleDownloadResult::Note(format!(
                "[Attachment `{display_label}` skipped: missing Feishu resource key]"
            ));
        }

        let limit = match spec.kind {
            InboundResourceKind::Image => self.max_image_bytes,
            InboundResourceKind::File => self.max_file_bytes,
        };

        let url = match build_resource_download_url(auth, raw_message_id, file_key, spec.kind) {
            Ok(url) => url,
            Err(error) => {
                return SingleDownloadResult::Note(format!(
                    "[Attachment `{display_label}` skipped: invalid resource URL ({error})]"
                ));
            }
        };

        let file_name_is_json = spec
            .file_name
            .as_deref()
            .is_some_and(|name| name.trim().to_ascii_lowercase().ends_with(".json"));
        let kind = spec.kind;

        let fetch_result = auth
            .with_bearer_retry(|token| {
                let client = auth.clone();
                let url = url.clone();
                async move {
                    let mut response = client
                        .http()
                        .get(url)
                        .bearer_auth(&token)
                        .send()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;

                    let status = response.status();
                    let retry_after_ms = parse_retry_after_ms(response.headers());
                    let content_type = parse_mime_header(response.headers());
                    let has_content_disposition =
                        response.headers().contains_key(CONTENT_DISPOSITION);
                    let content_length = response.content_length();

                    if !status.is_success() {
                        let err_bytes = read_bounded_body(
                            &mut response,
                            MAX_ERROR_BODY_READ_BYTES,
                            &client,
                            &token,
                        )
                        .await?;
                        client.parse_feishu_json_response(
                            status,
                            retry_after_ms,
                            &err_bytes,
                            Some(&token),
                        )?;
                        return Err(FeishuApiError::Http {
                            status: Some(status.as_u16()),
                            message: status.canonical_reason().unwrap_or("HTTP error").to_owned(),
                            retry_after_ms,
                        });
                    }

                    if let Some(len) = content_length
                        && len > limit
                    {
                        return Ok(ResourceFetchOutcome::TooLarge {
                            actual: Some(len),
                            limit,
                        });
                    }

                    let mut bytes = Vec::with_capacity(
                        content_length
                            .map(|len| usize::try_from(len.min(limit)).unwrap_or(0))
                            .unwrap_or(0)
                            .min(64 * 1024),
                    );
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?
                    {
                        let next_len = (bytes.len() as u64).saturating_add(chunk.len() as u64);
                        if next_len > limit {
                            return Ok(ResourceFetchOutcome::TooLarge {
                                actual: None,
                                limit,
                            });
                        }
                        bytes.extend_from_slice(&chunk);
                    }

                    if is_feishu_json_error_body(
                        kind,
                        content_type.as_deref(),
                        has_content_disposition,
                        file_name_is_json,
                        &bytes,
                    ) {
                        client.parse_feishu_json_response(
                            status,
                            retry_after_ms,
                            &bytes,
                            Some(&token),
                        )?;
                    }

                    if bytes.is_empty() {
                        return Ok(ResourceFetchOutcome::Empty);
                    }

                    Ok(ResourceFetchOutcome::Bytes {
                        bytes,
                        content_type,
                    })
                }
            })
            .await;

        let (bytes, content_type) = match fetch_result {
            Ok(ResourceFetchOutcome::Bytes {
                bytes,
                content_type,
            }) => (bytes, content_type),
            Ok(ResourceFetchOutcome::TooLarge { actual, limit }) => {
                let actual_desc = actual
                    .map(|size| format!("{size} bytes"))
                    .unwrap_or_else(|| "size".to_owned());
                return SingleDownloadResult::Note(format!(
                    "[Attachment `{display_label}` skipped: {} {actual_desc} exceeds {limit} byte limit]",
                    spec.kind.label()
                ));
            }
            Ok(ResourceFetchOutcome::Empty) => {
                return SingleDownloadResult::Note(format!(
                    "[Attachment `{display_label}` skipped: empty resource payload]"
                ));
            }
            Err(error) if error.api_code() == Some(FEISHU_CODE_UNSUPPORTED_RESOURCE) => {
                return SingleDownloadResult::Note(format!(
                    "[Attachment `{display_label}` skipped: Feishu resource type is not downloadable (code {FEISHU_CODE_UNSUPPORTED_RESOURCE})]"
                ));
            }
            Err(error) => {
                return SingleDownloadResult::Note(format!(
                    "[Attachment `{display_label}` could not be downloaded: {error}]"
                ));
            }
        };

        let (mime_type, inferred_ext) = resolve_mime_and_ext(
            spec.kind,
            content_type.as_deref(),
            spec.file_name.as_deref(),
            &bytes,
        );

        let fallback_base =
            sanitize_filename_segment(file_key, &format!("{}_{index}", spec.kind.label()));
        let base_name = match spec
            .file_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            Some(raw_name) => {
                let sanitized = sanitize_filename_segment(raw_name, &fallback_base);
                ensure_extension_if_missing(sanitized, spec.kind, inferred_ext)
            }
            None => ensure_extension_if_missing(fallback_base, spec.kind, inferred_ext),
        };

        let unique_name = reserve_unique_filename(claimed_names, &base_name, index);
        let root_dir = self.root_dir.clone();
        let msg_dir_owned = msg_dir.to_path_buf();
        let file_name_for_write = unique_name.clone();

        let write_result = tokio::task::spawn_blocking(move || {
            persist_private_attachment(&root_dir, &msg_dir_owned, &file_name_for_write, &bytes)
        })
        .await;

        match write_result {
            Ok(Ok(saved_path)) => SingleDownloadResult::Saved(InboundAttachment {
                name: unique_name,
                mime_type,
                uri_or_data: saved_path.to_string_lossy().into_owned(),
            }),
            Ok(Err(error)) => SingleDownloadResult::Note(format!(
                "[Attachment `{display_label}` could not be persisted locally: {error}]"
            )),
            Err(join_error) => SingleDownloadResult::Note(format!(
                "[Attachment `{display_label}` persistence task failed: {join_error}]"
            )),
        }
    }

    /// Removes staged attachment directories/files under `root_dir` older than `retention_days`.
    pub(crate) fn gc_expired(&self, now_ms: i64) -> usize {
        let retention_ms =
            i64::try_from(self.retention_days.saturating_mul(MS_PER_DAY)).unwrap_or(i64::MAX);
        let cutoff_ms = now_ms.saturating_sub(retention_ms);

        let Ok(entries) = fs::read_dir(&self.root_dir) else {
            return 0;
        };

        let mut removed = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let Some(mtime_ms) = system_time_to_unix_ms(modified) else {
                continue;
            };
            if mtime_ms > cutoff_ms {
                continue;
            }

            if meta.is_dir() {
                if fs::remove_dir_all(&path).is_ok() {
                    removed += 1;
                }
            } else if meta.is_file() && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Uploads a local image file to `POST /open-apis/im/v1/images` (`image_type=message`)
    /// and returns the Feishu `image_key`.
    pub(crate) async fn upload_outbound_image(
        &self,
        auth: &FeishuAuthClient,
        attachment: &OutboundAttachment,
    ) -> Result<String, ChannelDeliveryError> {
        let (bytes, file_name) = read_outbound_file_bytes(
            &attachment.path,
            &attachment.name,
            MAX_OUTBOUND_IMAGE_BYTES,
            "image",
        )
        .await?;
        let bytes = Arc::new(bytes);
        let mime = attachment
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned);

        let payload = auth
            .with_bearer_retry(|token| {
                let client = auth.clone();
                let bytes = Arc::clone(&bytes);
                let file_name = file_name.clone();
                let mime = mime.clone();
                async move {
                    let part = build_multipart_part(&bytes, &file_name, mime.as_deref());
                    let form = Form::new()
                        .text("image_type", "message")
                        .part("image", part);

                    let response = client
                        .http()
                        .post(client.api_url("/open-apis/im/v1/images"))
                        .bearer_auth(&token)
                        .multipart(form)
                        .send()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;

                    let status = response.status();
                    let retry_after_ms = parse_retry_after_ms(response.headers());
                    let body = response
                        .bytes()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                    client.parse_feishu_json_response(status, retry_after_ms, &body, Some(&token))
                }
            })
            .await
            .map_err(|err| err.to_delivery_error())?;

        payload
            .get("data")
            .and_then(|data| data.get("image_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                ChannelDeliveryError::permanent(
                    "Feishu /open-apis/im/v1/images response missing non-empty data.image_key",
                )
            })
    }

    /// Uploads a local file to `POST /open-apis/im/v1/files` (`file_type=stream`)
    /// and returns the Feishu `file_key`.
    pub(crate) async fn upload_outbound_file(
        &self,
        auth: &FeishuAuthClient,
        attachment: &OutboundAttachment,
    ) -> Result<String, ChannelDeliveryError> {
        let (bytes, file_name) = read_outbound_file_bytes(
            &attachment.path,
            &attachment.name,
            MAX_OUTBOUND_FILE_BYTES,
            "file",
        )
        .await?;
        let bytes = Arc::new(bytes);
        let mime = attachment
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned);

        let payload = auth
            .with_bearer_retry(|token| {
                let client = auth.clone();
                let bytes = Arc::clone(&bytes);
                let file_name = file_name.clone();
                let mime = mime.clone();
                async move {
                    let part = build_multipart_part(&bytes, &file_name, mime.as_deref());
                    let form = Form::new()
                        .text("file_type", "stream")
                        .text("file_name", file_name)
                        .part("file", part);

                    let response = client
                        .http()
                        .post(client.api_url("/open-apis/im/v1/files"))
                        .bearer_auth(&token)
                        .multipart(form)
                        .send()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;

                    let status = response.status();
                    let retry_after_ms = parse_retry_after_ms(response.headers());
                    let body = response
                        .bytes()
                        .await
                        .map_err(|err| client.map_reqwest_error(err, Some(&token)))?;
                    client.parse_feishu_json_response(status, retry_after_ms, &body, Some(&token))
                }
            })
            .await
            .map_err(|err| err.to_delivery_error())?;

        payload
            .get("data")
            .and_then(|data| data.get("file_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                ChannelDeliveryError::permanent(
                    "Feishu /open-apis/im/v1/files response missing non-empty data.file_key",
                )
            })
    }
}

fn build_multipart_part(bytes: &[u8], file_name: &str, mime: Option<&str>) -> Part {
    if let Some(mime_str) = mime
        && let Ok(part) = Part::bytes(bytes.to_vec())
            .file_name(file_name.to_owned())
            .mime_str(mime_str)
    {
        return part;
    }
    Part::bytes(bytes.to_vec()).file_name(file_name.to_owned())
}

async fn read_outbound_file_bytes(
    raw_path: &str,
    preferred_name: &str,
    max_bytes: u64,
    kind_label: &'static str,
) -> Result<(Vec<u8>, String), ChannelDeliveryError> {
    let trimmed_path = raw_path.trim();
    if trimmed_path.is_empty() || trimmed_path.contains('\0') {
        return Err(ChannelDeliveryError::permanent(format!(
            "outbound {kind_label} attachment path is empty or invalid"
        )));
    }
    let path = PathBuf::from(trimmed_path);
    let preferred_name = preferred_name.to_owned();

    tokio::task::spawn_blocking(move || {
        let meta = fs::metadata(&path).map_err(|err| {
            ChannelDeliveryError::permanent(format!(
                "outbound {kind_label} attachment could not be read: {err}"
            ))
        })?;
        if !meta.is_file() {
            return Err(ChannelDeliveryError::permanent(format!(
                "outbound {kind_label} attachment is not a regular file"
            )));
        }
        if meta.len() == 0 {
            return Err(ChannelDeliveryError::permanent(format!(
                "outbound {kind_label} attachment is empty"
            )));
        }
        if meta.len() > max_bytes {
            return Err(ChannelDeliveryError::permanent(format!(
                "outbound {kind_label} attachment size {} bytes exceeds Feishu limit of {max_bytes} bytes",
                meta.len()
            )));
        }

        let bytes = fs::read(&path).map_err(|err| {
            ChannelDeliveryError::permanent(format!(
                "failed reading outbound {kind_label} attachment: {err}"
            ))
        })?;
        if bytes.is_empty() || (bytes.len() as u64) > max_bytes {
            return Err(ChannelDeliveryError::permanent(format!(
                "outbound {kind_label} attachment size {} bytes is outside valid range (1..={max_bytes})",
                bytes.len()
            )));
        }

        let raw_name = if !preferred_name.trim().is_empty() {
            preferred_name
        } else {
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment")
                .to_owned()
        };
        let sanitized_name = sanitize_filename_segment(&raw_name, "attachment");
        Ok((bytes, sanitized_name))
    })
    .await
    .map_err(|err| {
        ChannelDeliveryError::permanent(format!(
            "outbound {kind_label} read task panicked: {err}"
        ))
    })?
}

fn build_resource_download_url(
    auth: &FeishuAuthClient,
    message_id: &str,
    file_key: &str,
    kind: InboundResourceKind,
) -> Result<Url, String> {
    let mut url =
        Url::parse(&auth.api_url("/open-apis/im/v1/messages")).map_err(|err| err.to_string())?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "base URL cannot be a base".to_owned())?;
        segments.push(message_id);
        segments.push("resources");
        segments.push(file_key);
    }
    url.query_pairs_mut().append_pair("type", kind.query_type());
    Ok(url)
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    max_bytes: usize,
    client: &FeishuAuthClient,
    token: &str,
) -> Result<Vec<u8>, FeishuApiError> {
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| client.map_reqwest_error(err, Some(token)))?
    {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    Ok(buf)
}

fn parse_mime_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(CONTENT_TYPE)?.to_str().ok()?;
    let mime = raw.split(';').next()?.trim().to_ascii_lowercase();
    (!mime.is_empty()).then_some(mime)
}

fn is_feishu_json_error_body(
    kind: InboundResourceKind,
    content_type: Option<&str>,
    has_content_disposition: bool,
    file_name_is_json: bool,
    bytes: &[u8],
) -> bool {
    if has_content_disposition || bytes.len() > MAX_JSON_ERROR_ENVELOPE_BYTES {
        return false;
    }
    if content_type != Some("application/json") {
        return false;
    }
    if kind == InboundResourceKind::File && file_name_is_json {
        return false;
    }
    let Ok(parsed) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let Some(obj) = parsed.as_object() else {
        return false;
    };
    obj.get("code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
        && obj.get("msg").and_then(Value::as_str).is_some()
}

fn resolve_mime_and_ext(
    kind: InboundResourceKind,
    header_mime: Option<&str>,
    file_name: Option<&str>,
    bytes: &[u8],
) -> (Option<String>, Option<&'static str>) {
    match kind {
        InboundResourceKind::Image => {
            if let Some((sniffed_mime, sniffed_ext)) = sniff_image_magic(bytes) {
                return (Some(sniffed_mime.to_owned()), Some(sniffed_ext));
            }
            if let Some(mime) = header_mime
                && mime.starts_with("image/")
            {
                return (Some(mime.to_owned()), ext_for_mime(mime));
            }
            if let Some((mime, ext)) = file_name.and_then(guess_image_mime_from_filename) {
                return (Some(mime.to_owned()), Some(ext));
            }
            (Some("image/png".to_owned()), Some("png"))
        }
        InboundResourceKind::File => {
            let allow_image_sniff = match header_mime {
                None | Some("application/octet-stream") => true,
                Some(mime) => mime.starts_with("image/"),
            };
            if allow_image_sniff && let Some((sniffed_mime, sniffed_ext)) = sniff_image_magic(bytes)
            {
                return (Some(sniffed_mime.to_owned()), Some(sniffed_ext));
            }
            if let Some(mime) = header_mime
                && mime != "application/octet-stream"
            {
                return (Some(mime.to_owned()), ext_for_mime(mime));
            }
            if let Some((mime, ext)) = file_name.and_then(guess_file_mime_from_filename) {
                return (Some(mime.to_owned()), Some(ext));
            }
            (
                header_mime
                    .map(str::to_owned)
                    .or_else(|| Some("application/octet-stream".to_owned())),
                None,
            )
        }
    }
}

fn sniff_image_magic(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(("image/png", "png"));
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(("image/gif", "gif"));
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    if is_valid_bmp(bytes) {
        return Some(("image/bmp", "bmp"));
    }
    None
}

fn is_valid_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 26 || &bytes[0..2] != b"BM" {
        return false;
    }
    let declared_size = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize;
    if declared_size != bytes.len() {
        return false;
    }
    if bytes[6..10] != [0, 0, 0, 0] {
        return false;
    }
    let dib_header_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    matches!(dib_header_size, 12 | 40 | 52 | 56 | 108 | 124)
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" => Some("bmp"),
        "application/pdf" => Some("pdf"),
        "text/plain" => Some("txt"),
        "text/markdown" => Some("md"),
        "text/csv" => Some("csv"),
        "application/json" => Some("json"),
        _ => None,
    }
}

fn guess_image_mime_from_filename(name: &str) -> Option<(&'static str, &'static str)> {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image/png", "png")),
        "jpg" | "jpeg" => Some(("image/jpeg", "jpg")),
        "gif" => Some(("image/gif", "gif")),
        "webp" => Some(("image/webp", "webp")),
        "bmp" => Some(("image/bmp", "bmp")),
        _ => None,
    }
}

fn guess_file_mime_from_filename(name: &str) -> Option<(&'static str, &'static str)> {
    if let Some(pair) = guess_image_mime_from_filename(name) {
        return Some(pair);
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => Some(("application/pdf", "pdf")),
        "txt" | "log" => Some(("text/plain", "txt")),
        "md" | "markdown" => Some(("text/markdown", "md")),
        "json" => Some(("application/json", "json")),
        "csv" => Some(("text/csv", "csv")),
        "xml" => Some(("application/xml", "xml")),
        "zip" => Some(("application/zip", "zip")),
        _ => None,
    }
}

fn ensure_extension_if_missing(
    name: String,
    kind: InboundResourceKind,
    inferred_ext: Option<&str>,
) -> String {
    if kind != InboundResourceKind::Image {
        return name;
    }
    let has_ext = Path::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| !e.is_empty());
    if has_ext {
        return name;
    }
    if let Some(ext) = inferred_ext {
        format!("{name}.{ext}")
    } else {
        name
    }
}

/// Sanitizes an untrusted Feishu `message_id` into a guaranteed single normal path segment.
pub(crate) fn sanitize_message_id_segment(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut cleaned = String::with_capacity(trimmed.len().min(MAX_MESSAGE_ID_BYTES));
    for ch in trimmed.chars() {
        if cleaned.len() >= MAX_MESSAGE_ID_BYTES {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            cleaned.push(ch);
        } else {
            cleaned.push('_');
        }
    }
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == '_').to_owned();

    let suffix = if cleaned != trimmed || cleaned.is_empty() {
        Some(format!("{:08x}", fnv1a_hash(trimmed.as_bytes())))
    } else {
        None
    };

    let candidate = match (cleaned.is_empty(), suffix) {
        (true, Some(hash)) => format!("msg_{hash}"),
        (true, None) => "msg_unknown".to_owned(),
        (false, Some(hash)) => format!("{cleaned}_{hash}"),
        (false, None) => cleaned,
    };

    assert_single_normal_segment(&candidate, "msg_unknown")
}

/// Sanitizes an untrusted filename into a guaranteed single normal path segment without traversal.
pub(crate) fn sanitize_filename_segment(raw: &str, fallback: &str) -> String {
    let last_part = raw
        .trim()
        .split(['/', '\\'])
        .rfind(|part| !part.trim().is_empty() && *part != "." && *part != "..")
        .unwrap_or("");

    let mut cleaned = String::with_capacity(last_part.len().min(MAX_FILENAME_BYTES));
    for ch in last_part.chars() {
        if ch == '\0' || ch == '/' || ch == '\\' || ch == ':' || ch == '"' || ch.is_control() {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }
    let mut cleaned = cleaned.trim_start_matches('.').trim().to_owned();
    if cleaned.len() > MAX_FILENAME_BYTES {
        cleaned = truncate_preserving_ext(&cleaned, MAX_FILENAME_BYTES);
    }

    assert_single_normal_segment(&cleaned, fallback)
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

fn truncate_preserving_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_owned();
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= MAX_PRESERVED_EXT_BYTES
    {
        let keep_stem_bytes = max_bytes.saturating_sub(ext.len() + 1);
        if keep_stem_bytes > 0 {
            let truncated_stem = truncate_utf8_bytes(stem, keep_stem_bytes)
                .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            if !truncated_stem.is_empty() {
                return format!("{truncated_stem}.{ext}");
            }
        }
    }
    truncate_utf8_bytes(name, max_bytes)
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_owned()
}

fn assert_single_normal_segment(candidate: &str, fallback: &str) -> String {
    let is_safe = |value: &str| -> bool {
        if value.is_empty()
            || value == "."
            || value == ".."
            || value.contains("..")
            || value.contains('/')
            || value.contains('\\')
            || value.contains('\0')
        {
            return false;
        }
        let mut comps = Path::new(value).components();
        matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
    };

    if is_safe(candidate) {
        candidate.to_owned()
    } else if is_safe(fallback) {
        fallback.to_owned()
    } else {
        "attachment".to_owned()
    }
}

fn reserve_unique_filename(
    claimed: &Arc<Mutex<HashSet<String>>>,
    candidate: &str,
    index: usize,
) -> String {
    let mut guard = claimed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.insert(candidate.to_owned()) {
        return candidate.to_owned();
    }

    let (stem, ext) = match candidate.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (candidate, None),
    };

    let mut suffix = index.max(1);
    loop {
        let next = match ext {
            Some(ext) => format!("{stem}_{suffix}.{ext}"),
            None => format!("{stem}_{suffix}"),
        };
        if guard.insert(next.clone()) {
            return next;
        }
        suffix += 1;
    }
}

fn persist_private_attachment(
    root_dir: &Path,
    msg_dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    ensure_private_dir(root_dir)?;
    ensure_private_dir(msg_dir)?;

    let target_path = msg_dir.join(file_name);
    if target_path.parent() != Some(msg_dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sanitized attachment path escaped message directory",
        ));
    }

    let temp_name = format!(".tmp_{}", Uuid::now_v7());
    let temp_path = msg_dir.join(temp_name);

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let mut file = options.open(&temp_path)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
    }

    if let Ok(meta) = fs::symlink_metadata(&target_path)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&temp_path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to overwrite symlink attachment target",
        ));
    }

    fs::rename(&temp_path, &target_path)?;
    Ok(target_path)
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "attachment directory `{}` is not a real directory",
                    dir.display()
                ),
            ));
        }
    } else {
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn system_time_to_unix_ms(time: SystemTime) -> Option<i64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_millis()).ok()
}

fn fnv1a_hash(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use pi_plugin::channel::{
        ChannelDeliveryError, ChannelRuntimeContext, InboundEnvelope, InboundKind, InboxAdmitError,
        InboxReceipt, InboxSink, OutboundAttachment, OutboundAttachmentKind,
    };
    use serde::Deserialize;
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, Notify};
    use uuid::Uuid;

    use super::*;
    use crate::FeishuOptions;
    use crate::auth::{FEISHU_CODE_RATE_LIMITED_1, FEISHU_CODE_TOKEN_INVALID_1};
    use crate::inbound::FeishuInboundRouter;
    use crate::ws_proto::MESSAGE_TYPE_EVENT;

    const TEST_APP_ID: &str = "cli_attach_test_001";
    const TEST_APP_SECRET: &str = "sec_attach_secret_never_leak_12345";
    const PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("pi-feishu-{label}-{}", Uuid::now_v7()));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Default)]
    struct RecordingInbox {
        envelopes: Mutex<Vec<InboundEnvelope>>,
        notify: Notify,
    }

    impl RecordingInbox {
        async fn snapshot(&self) -> Vec<InboundEnvelope> {
            self.envelopes.lock().await.clone()
        }

        async fn wait_for_len(&self, expected: usize, timeout: Duration) -> Vec<InboundEnvelope> {
            let deadline = Instant::now() + timeout;
            loop {
                let current = self.envelopes.lock().await.clone();
                if current.len() >= expected {
                    return current;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for {expected} envelopes, only got {}",
                    current.len()
                );
                let _ = tokio::time::timeout(remaining, self.notify.notified()).await;
            }
        }
    }

    impl InboxSink for RecordingInbox {
        fn admit<'life0, 'async_trait>(
            &'life0 self,
            envelope: InboundEnvelope,
        ) -> Pin<
            Box<dyn Future<Output = Result<InboxReceipt, InboxAdmitError>> + Send + 'async_trait>,
        >
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                self.envelopes.lock().await.push(envelope);
                self.notify.notify_waiters();
                Ok(InboxReceipt::accepted(Uuid::now_v7().to_string()))
            })
        }
    }

    #[derive(Clone, Default)]
    struct MockAttachmentServerState {
        token_hits: Arc<AtomicUsize>,
        image_upload_hits: Arc<AtomicUsize>,
        file_upload_hits: Arc<AtomicUsize>,
        last_image_upload_body: Arc<Mutex<Vec<u8>>>,
        last_file_upload_body: Arc<Mutex<Vec<u8>>>,
        force_next_image_upload_mode: Arc<Mutex<Option<String>>>,
        force_next_file_upload_mode: Arc<Mutex<Option<String>>>,
    }

    #[derive(Deserialize)]
    struct ResourceQuery {
        #[serde(rename = "type")]
        resource_type: Option<String>,
    }

    async fn spawn_mock_attachment_server(state: MockAttachmentServerState) -> String {
        let app = Router::new()
            .route(
                "/open-apis/auth/v3/tenant_access_token/internal",
                post(|State(state): State<MockAttachmentServerState>| async move {
                    let hit = state.token_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let token = format!("t-attach-tok-v{hit}");
                    (
                        StatusCode::OK,
                        Json(json!({
                            "code": 0,
                            "msg": "ok",
                            "tenant_access_token": token,
                            "expire": 7200
                        })),
                    )
                }),
            )
            .route(
                "/open-apis/im/v1/messages/{message_id}/resources/{file_key}",
                get(
                    |AxumPath((_message_id, file_key)): AxumPath<(String, String)>,
                     Query(query): Query<ResourceQuery>,
                     headers: HeaderMap| async move {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        assert!(auth.starts_with("Bearer t-attach-tok-"));
                        let rtype = query.resource_type.as_deref().unwrap_or("");

                        match file_key.as_str() {
                            "img_fast_1" => {
                                assert_eq!(rtype, "image");
                                (
                                    StatusCode::OK,
                                    [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                                    Bytes::from_static(PNG_BYTES),
                                )
                                    .into_response()
                            }
                            "img_slow_1" => {
                                assert_eq!(rtype, "image");
                                tokio::time::sleep(Duration::from_millis(1_600)).await;
                                (
                                    StatusCode::OK,
                                    [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                                    Bytes::from_static(PNG_BYTES),
                                )
                                    .into_response()
                            }
                            "key_234043" => (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "code": FEISHU_CODE_UNSUPPORTED_RESOURCE,
                                    "msg": "The resource type is not supported"
                                })),
                            )
                                .into_response(),
                            "img_too_large_header" => {
                                let mut resp_headers = HeaderMap::new();
                                resp_headers.insert(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("image/png"),
                                );
                                resp_headers.insert(
                                    header::CONTENT_LENGTH,
                                    HeaderValue::from_static("10485761"),
                                );
                                (StatusCode::OK, resp_headers, Bytes::from_static(b"ignored"))
                                    .into_response()
                            }
                            "file_too_large_body" => {
                                assert_eq!(rtype, "file");
                                let oversized = vec![b'x'; 2048];
                                (
                                    StatusCode::OK,
                                    [(
                                        header::CONTENT_TYPE,
                                        HeaderValue::from_static("application/octet-stream"),
                                    )],
                                    Bytes::from(oversized),
                                )
                                    .into_response()
                            }
                            "file_ok_1" => {
                                assert_eq!(rtype, "file");
                                (
                                    StatusCode::OK,
                                    [(
                                        header::CONTENT_TYPE,
                                        HeaderValue::from_static("text/plain"),
                                    )],
                                    Bytes::from_static(b"hello attachment file"),
                                )
                                    .into_response()
                            }
                            "file_bm25_plain" => {
                                assert_eq!(rtype, "file");
                                (
                                    StatusCode::OK,
                                    [(
                                        header::CONTENT_TYPE,
                                        HeaderValue::from_static("text/plain; charset=utf-8"),
                                    )],
                                    Bytes::from_static(
                                        b"BM25 ranking algorithm scores documents by term frequency and inverse document frequency.",
                                    ),
                                )
                                    .into_response()
                            }
                            "file_bm25_octet" => {
                                assert_eq!(rtype, "file");
                                (
                                    StatusCode::OK,
                                    [(
                                        header::CONTENT_TYPE,
                                        HeaderValue::from_static("application/octet-stream"),
                                    )],
                                    Bytes::from_static(
                                        b"BM25 ranking algorithm scores documents by term frequency and inverse document frequency.",
                                    ),
                                )
                                    .into_response()
                            }
                            "file_valid_bmp" => {
                                assert_eq!(rtype, "file");
                                let mut bmp = vec![0u8; 58];
                                bmp[0] = b'B';
                                bmp[1] = b'M';
                                bmp[2..6].copy_from_slice(&(58u32).to_le_bytes());
                                bmp[10..14].copy_from_slice(&(54u32).to_le_bytes());
                                bmp[14..18].copy_from_slice(&(40u32).to_le_bytes());
                                (
                                    StatusCode::OK,
                                    [(
                                        header::CONTENT_TYPE,
                                        HeaderValue::from_static("application/octet-stream"),
                                    )],
                                    Bytes::from(bmp),
                                )
                                    .into_response()
                            }
                            _ => (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
                                Bytes::from_static(PNG_BYTES),
                            )
                                .into_response(),
                        }
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/images",
                post(
                    |State(state): State<MockAttachmentServerState>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        state.image_upload_hits.fetch_add(1, Ordering::SeqCst);
                        let ct = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        assert!(
                            ct.starts_with("multipart/form-data"),
                            "expected multipart/form-data, got {ct}"
                        );
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        let mode = state.force_next_image_upload_mode.lock().await.take();
                        match mode.as_deref() {
                            Some("token_invalid_once") => {
                                return (
                                    StatusCode::OK,
                                    Json(json!({
                                        "code": FEISHU_CODE_TOKEN_INVALID_1,
                                        "msg": format!("expired token {auth} secret={TEST_APP_SECRET}")
                                    })),
                                )
                                    .into_response();
                            }
                            Some("rate_limit_429_plain") => {
                                return (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    [(header::RETRY_AFTER, HeaderValue::from_static("7"))],
                                    "Too Many Requests",
                                )
                                    .into_response();
                            }
                            Some("rate_limit_api") => {
                                return (
                                    StatusCode::OK,
                                    Json(json!({
                                        "code": FEISHU_CODE_RATE_LIMITED_1,
                                        "msg": "frequency limit"
                                    })),
                                )
                                    .into_response();
                            }
                            Some("permanent_230002") => {
                                return (
                                    StatusCode::FORBIDDEN,
                                    Json(json!({
                                        "code": 230002,
                                        "msg": format!("bot not in chat {TEST_APP_SECRET}")
                                    })),
                                )
                                    .into_response();
                            }
                            _ => {}
                        }
                        *state.last_image_upload_body.lock().await = body.to_vec();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": {
                                    "image_key": "img_v3_uploaded_001"
                                }
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/open-apis/im/v1/files",
                post(
                    |State(state): State<MockAttachmentServerState>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        state.file_upload_hits.fetch_add(1, Ordering::SeqCst);
                        let ct = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        assert!(
                            ct.starts_with("multipart/form-data"),
                            "expected multipart/form-data, got {ct}"
                        );
                        let mode = state.force_next_file_upload_mode.lock().await.take();
                        if mode.as_deref() == Some("rate_limit_230020") {
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "code": 230020,
                                    "msg": "rate limited"
                                })),
                            )
                                .into_response();
                        }
                        *state.last_file_upload_body.lock().await = body.to_vec();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "code": 0,
                                "msg": "ok",
                                "data": {
                                    "file_key": "file_v3_uploaded_001"
                                }
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock attachment server");
        let addr = listener.local_addr().expect("mock server addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn p2p_image_event_bytes(event_id: &str, message_id: &str, image_key: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": "2.0",
            "header": {
                "event_id": event_id,
                "event_type": "im.message.receive_v1",
                "create_time": "1730000000000"
            },
            "event": {
                "sender": {
                    "sender_id": { "open_id": "ou_owner_1" },
                    "sender_type": "user"
                },
                "message": {
                    "message_id": message_id,
                    "chat_id": "oc_p2p_attach",
                    "chat_type": "p2p",
                    "message_type": "image",
                    "content": serde_json::to_string(&json!({ "image_key": image_key })).unwrap(),
                    "create_time": "1730000000000"
                }
            }
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn inbound_attachment_fast_path_saves_0700_0600_and_slow_download_returns_ack_within_1200ms_then_admits_async()
     {
        let state = MockAttachmentServerState::default();
        let base_url = spawn_mock_attachment_server(state.clone()).await;
        let tmp = TempTestDir::new("attachments");
        let root_dir = tmp.path().join("daemon").join("attachments").join("feishu");

        let options = FeishuOptions {
            domain: base_url,
            app_id: TEST_APP_ID.to_owned(),
            app_secret: Some(TEST_APP_SECRET.to_owned()),
            attachment_dir: Some(root_dir.clone()),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).expect("build auth client");
        let store = FeishuAttachmentStore::from_options(&options);
        assert_eq!(store.root_dir(), root_dir.as_path());

        let router = FeishuInboundRouter::new(options.clone(), auth.clone(), store.clone());
        let inbox = Arc::new(RecordingInbox::default());
        let runtime = ChannelRuntimeContext::new(inbox.clone());

        // 1. Fast path download: saves 0700 dir + 0600 file and populates local path in InboundAttachment.uri_or_data.
        let fast_payload = p2p_image_event_bytes("ev_fast_1", "om_fast_1", "img_fast_1");
        let fast_outcome = router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &fast_payload, &runtime)
            .await;
        assert_eq!(fast_outcome.code, 200);
        let envelopes = inbox.snapshot().await;
        assert_eq!(envelopes.len(), 1);
        let InboundKind::Prompt { attachments, .. } = &envelopes[0].kind else {
            panic!("expected Prompt envelope, got {:?}", envelopes[0].kind);
        };
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].mime_type.as_deref(), Some("image/png"));
        let saved_path = PathBuf::from(&attachments[0].uri_or_data);
        assert!(
            saved_path.starts_with(&root_dir),
            "saved path must live under attachment_dir: {}",
            saved_path.display()
        );
        assert_eq!(fs::read(&saved_path).expect("read saved image"), PNG_BYTES);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root_mode = fs::metadata(&root_dir).unwrap().permissions().mode() & 0o777;
            let msg_dir = saved_path.parent().unwrap();
            let dir_mode = fs::metadata(msg_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(root_mode, 0o700, "attachment root_dir must be 0700");
            assert_eq!(dir_mode, 0o700, "message attachment dir must be 0700");
            assert_eq!(file_mode, 0o600, "attachment file must be 0600");
        }

        // 2. Slow download (1.6s): WS ACK returns code 200 in < 1.4s, then background task admits asynchronously.
        let slow_payload = p2p_image_event_bytes("ev_slow_1", "om_slow_1", "img_slow_1");
        let started = Instant::now();
        let slow_outcome = router
            .handle_ws_data_frame(MESSAGE_TYPE_EVENT, &slow_payload, &runtime)
            .await;
        let elapsed = started.elapsed();
        assert_eq!(slow_outcome.code, 200);
        assert!(
            elapsed < Duration::from_millis(1_400),
            "slow download must return WS ACK within 1.4s (1.2s fast-path budget), took {elapsed:?}"
        );
        assert_eq!(inbox.snapshot().await.len(), 1);

        let after_bg = inbox.wait_for_len(2, Duration::from_secs(3)).await;
        assert_eq!(after_bg.len(), 2);
        let InboundKind::Prompt {
            attachments: slow_attachments,
            ..
        } = &after_bg[1].kind
        else {
            panic!("expected Prompt for async slow download");
        };
        assert_eq!(slow_attachments.len(), 1);
        let slow_path = PathBuf::from(&slow_attachments[0].uri_or_data);
        assert!(slow_path.starts_with(&root_dir));
        assert_eq!(
            fs::read(&slow_path).expect("read slow saved image"),
            PNG_BYTES
        );

        // 3. 234043, size limits (image & file), max 8 per message, and path traversal sanitization.
        let capped_store = FeishuAttachmentStore::new(root_dir.clone(), 10 * 1024 * 1024, 1024, 7);
        let mut specs = vec![
            InboundResourceSpec {
                kind: InboundResourceKind::Image,
                file_key: "key_234043".to_owned(),
                file_name: None,
            },
            InboundResourceSpec {
                kind: InboundResourceKind::Image,
                file_key: "img_too_large_header".to_owned(),
                file_name: Some("huge.png".to_owned()),
            },
            InboundResourceSpec {
                kind: InboundResourceKind::File,
                file_key: "file_too_large_body".to_owned(),
                file_name: Some("big.bin".to_owned()),
            },
            InboundResourceSpec {
                kind: InboundResourceKind::File,
                file_key: "file_ok_1".to_owned(),
                file_name: Some("../../.ssh/id_rsa".to_owned()),
            },
        ];
        for idx in 0..6 {
            specs.push(InboundResourceSpec {
                kind: InboundResourceKind::Image,
                file_key: format!("img_extra_{idx}"),
                file_name: None,
            });
        }
        let batch = capped_store
            .download_message_resources(&auth, "../../escape_msg", &specs)
            .await;
        assert_eq!(batch.attachments.len(), 5);
        assert!(
            batch.notes.iter().any(|n| n.contains("234043")),
            "expected 234043 skip note, got {:?}",
            batch.notes
        );
        assert!(
            batch.notes.iter().any(|n| n.contains("huge.png")),
            "expected oversized image skip note, got {:?}",
            batch.notes
        );
        assert!(
            batch.notes.iter().any(|n| n.contains("big.bin")),
            "expected oversized file skip note, got {:?}",
            batch.notes
        );
        assert!(
            batch
                .notes
                .iter()
                .any(|n| n.contains("2") && n.contains("8")),
            "expected 8-attachment cap note, got {:?}",
            batch.notes
        );
        for att in &batch.attachments {
            let p = PathBuf::from(&att.uri_or_data);
            assert!(
                p.starts_with(&root_dir),
                "path traversal must remain strictly inside root_dir: {}",
                p.display()
            );
            assert!(
                !att.uri_or_data.contains(".."),
                "sanitized path must not contain `..`: {}",
                att.uri_or_data
            );
        }

        // 4. 7-day GC removes old directories while keeping recent ones.
        let gc_root = tmp.path().join("gc_store");
        let gc_store = FeishuAttachmentStore::new(gc_root.clone(), 1024, 1024, 7);
        let old_dir = gc_root.join("om_old_8d");
        let recent_dir = gc_root.join("om_recent_2d");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&recent_dir).unwrap();
        fs::write(old_dir.join("a.png"), b"old").unwrap();
        fs::write(recent_dir.join("b.png"), b"new").unwrap();
        let now = SystemTime::now();
        let eight_days_ago = now - Duration::from_secs(8 * 86_400);
        let two_days_ago = now - Duration::from_secs(2 * 86_400);
        fs::File::open(&old_dir)
            .unwrap()
            .set_modified(eight_days_ago)
            .unwrap();
        fs::File::open(&recent_dir)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();
        let now_ms = i64::try_from(now.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
        let removed = gc_store.gc_expired(now_ms);
        assert_eq!(removed, 1);
        assert!(!old_dir.exists(), "8-day-old directory must be removed");
        assert!(recent_dir.exists(), "2-day-old directory must be retained");

        // 5. Outbound image & file uploads (including token retry + retryable/permanent error mapping).
        let out_img_path = tmp.path().join("plot.png");
        let out_file_path = tmp.path().join("report.txt");
        fs::write(&out_img_path, PNG_BYTES).unwrap();
        fs::write(&out_file_path, b"quarterly metrics").unwrap();

        let out_img = OutboundAttachment {
            name: "plot.png".to_owned(),
            path: out_img_path.to_string_lossy().into_owned(),
            mime_type: Some("image/png".to_owned()),
            kind: OutboundAttachmentKind::Image,
        };
        let out_file = OutboundAttachment {
            name: "report.txt".to_owned(),
            path: out_file_path.to_string_lossy().into_owned(),
            mime_type: Some("text/plain".to_owned()),
            kind: OutboundAttachmentKind::File,
        };

        *state.force_next_image_upload_mode.lock().await = Some("token_invalid_once".to_owned());
        let img_key = store
            .upload_outbound_image(&auth, &out_img)
            .await
            .expect("upload_outbound_image must retry 99991663 and return image_key");
        assert_eq!(img_key, "img_v3_uploaded_001");
        let img_body =
            String::from_utf8_lossy(&state.last_image_upload_body.lock().await).into_owned();
        assert!(
            img_body.contains("name=\"image_type\""),
            "missing image_type field"
        );
        assert!(img_body.contains("message"), "expected image_type=message");
        assert!(img_body.contains("name=\"image\""), "missing image field");

        let file_key = store
            .upload_outbound_file(&auth, &out_file)
            .await
            .expect("upload_outbound_file must return file_key");
        assert_eq!(file_key, "file_v3_uploaded_001");
        let file_body =
            String::from_utf8_lossy(&state.last_file_upload_body.lock().await).into_owned();
        assert!(
            file_body.contains("name=\"file_type\""),
            "missing file_type field"
        );
        assert!(file_body.contains("stream"), "expected file_type=stream");
        assert!(
            file_body.contains("name=\"file_name\""),
            "missing file_name field"
        );
        assert!(file_body.contains("report.txt"), "missing file_name value");
        assert!(file_body.contains("name=\"file\""), "missing file field");

        *state.force_next_image_upload_mode.lock().await = Some("rate_limit_429_plain".to_owned());
        let err_429 = store
            .upload_outbound_image(&auth, &out_img)
            .await
            .expect_err("429 must fail retryably");
        assert!(
            matches!(
                err_429,
                ChannelDeliveryError::Retryable {
                    retry_after_ms: Some(7_000),
                    ..
                }
            ),
            "expected Retryable with retry_after_ms=7000, got {err_429:?}"
        );

        *state.force_next_image_upload_mode.lock().await = Some("rate_limit_api".to_owned());
        let err_99991400 = store
            .upload_outbound_image(&auth, &out_img)
            .await
            .unwrap_err();
        assert!(
            err_99991400.is_retryable(),
            "99991400 must be retryable: {err_99991400:?}"
        );

        *state.force_next_file_upload_mode.lock().await = Some("rate_limit_230020".to_owned());
        let err_230020 = store
            .upload_outbound_file(&auth, &out_file)
            .await
            .unwrap_err();
        assert!(
            err_230020.is_retryable(),
            "230020 must be retryable: {err_230020:?}"
        );

        *state.force_next_image_upload_mode.lock().await = Some("permanent_230002".to_owned());
        let err_perm = store
            .upload_outbound_image(&auth, &out_img)
            .await
            .unwrap_err();
        assert!(
            matches!(err_perm, ChannelDeliveryError::Permanent { .. }),
            "230002 must be permanent, got {err_perm:?}"
        );
        assert!(
            !err_perm.to_string().contains(TEST_APP_SECRET),
            "error must redact app_secret: {err_perm}"
        );

        // Missing local outbound file fails with Permanent error without issuing network requests.
        let missing = OutboundAttachment {
            name: "missing.txt".to_owned(),
            path: tmp
                .path()
                .join("does-not-exist.txt")
                .to_string_lossy()
                .into_owned(),
            mime_type: None,
            kind: OutboundAttachmentKind::File,
        };
        let missing_err = store
            .upload_outbound_file(&auth, &missing)
            .await
            .expect_err("missing outbound file must fail permanently");
        assert!(matches!(
            missing_err,
            ChannelDeliveryError::Permanent { .. }
        ));
    }

    #[tokio::test]
    async fn bm_prefixed_file_is_not_misclassified_as_bmp_and_long_cjk_filename_persists_under_name_max()
     {
        let state = MockAttachmentServerState::default();
        let base_url = spawn_mock_attachment_server(state).await;
        let tmp = TempTestDir::new("attachments-regressions");
        let root_dir = tmp.path().join("feishu");

        let options = FeishuOptions {
            domain: base_url,
            app_id: TEST_APP_ID.to_owned(),
            app_secret: Some(TEST_APP_SECRET.to_owned()),
            attachment_dir: Some(root_dir.clone()),
            ..FeishuOptions::default()
        };
        let auth = FeishuAuthClient::from_options(&options).expect("build auth client");
        let store = FeishuAttachmentStore::from_options(&options);

        // 1. Files starting with "BM25 ranking..." must NOT be misclassified as image/bmp,
        //    even under application/octet-stream, while a genuine BMP file still detects image/bmp.
        let long_cjk_name = format!("{}.pdf", "需求".repeat(50)); // 100 CJK chars (300 UTF-8 bytes) + ".pdf" = 304 bytes
        assert!(long_cjk_name.len() > 255);

        let specs = vec![
            InboundResourceSpec {
                kind: InboundResourceKind::File,
                file_key: "file_bm25_plain".to_owned(),
                file_name: Some("bm25_notes.txt".to_owned()),
            },
            InboundResourceSpec {
                kind: InboundResourceKind::File,
                file_key: "file_bm25_octet".to_owned(),
                file_name: Some("bm25_raw".to_owned()),
            },
            InboundResourceSpec {
                kind: InboundResourceKind::File,
                file_key: "file_valid_bmp".to_owned(),
                file_name: Some("diagram.bin".to_owned()),
            },
            InboundResourceSpec {
                kind: InboundResourceKind::File,
                file_key: "file_ok_1".to_owned(),
                file_name: Some(long_cjk_name),
            },
        ];

        let batch = store
            .download_message_resources(&auth, "om_regression_1", &specs)
            .await;
        assert!(
            batch.notes.is_empty(),
            "expected all 4 attachments to persist cleanly without ENAMETOOLONG or errors, notes: {:?}",
            batch.notes
        );
        assert_eq!(batch.attachments.len(), 4);

        // BM25 text/plain stays text/plain.
        assert_eq!(
            batch.attachments[0].mime_type.as_deref(),
            Some("text/plain")
        );
        // BM25 application/octet-stream without extension stays application/octet-stream (NOT image/bmp).
        assert_eq!(
            batch.attachments[1].mime_type.as_deref(),
            Some("application/octet-stream")
        );
        // Genuine BMP header under application/octet-stream still sniffs image/bmp.
        assert_eq!(batch.attachments[2].mime_type.as_deref(), Some("image/bmp"));
        // 100-char CJK filename is capped by UTF-8 byte length (<= 180 bytes), preserves .pdf, and exists on disk.
        let cjk_att = &batch.attachments[3];
        assert!(
            cjk_att.name.len() <= 180,
            "sanitized CJK filename must be <= 180 UTF-8 bytes, got {} bytes ({})",
            cjk_att.name.len(),
            cjk_att.name
        );
        assert!(
            cjk_att.name.ends_with(".pdf"),
            "truncated CJK filename must preserve .pdf extension: {}",
            cjk_att.name
        );
        assert_eq!(
            fs::read(&cjk_att.uri_or_data).expect("read persisted long CJK attachment"),
            b"hello attachment file"
        );

        // Explicit non-image header MIME on a File resource is respected even if bytes match image magic.
        assert_eq!(
            resolve_mime_and_ext(
                InboundResourceKind::File,
                Some("text/plain"),
                Some("dump.txt"),
                PNG_BYTES
            )
            .0
            .as_deref(),
            Some("text/plain")
        );

        // Extensionless 100-char CJK filename is also bounded to <= 180 UTF-8 bytes at a valid char boundary.
        let bare_cjk = sanitize_filename_segment(&"文档".repeat(50), "fallback");
        assert!(bare_cjk.len() <= MAX_FILENAME_BYTES);
        assert!(!bare_cjk.is_empty());
    }
}
