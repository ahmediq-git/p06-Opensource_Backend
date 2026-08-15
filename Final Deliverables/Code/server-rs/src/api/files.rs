//! `/api/files/*` -- `routers/files.ts`.
//!
//! Local storage is fully implemented. Azure Blob Storage is stubbed; see
//! [`crate::files`] for why, and what the stub returns.

use axum::body::Body;
use axum::extract::{Multipart, Path, Query as UrlQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::{ApiError, ApiOk, ApiResult, ok};
use crate::files::{self, BLOB_STORAGE, LOCAL_STORAGE};
use crate::state::AppState;
use crate::store::names;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", post(upload).get(download))
        .route("/filecontent", get(file_content))
        .route("/url", get(file_url))
        .route("/metadata", get(file_metadata))
        .route("/list", get(list_files))
        .route("/file_settings", get(file_settings))
        .route("/sas", post(sas))
        .route("/{id}", axum::routing::delete(delete_file))
}

/// Upload size ceiling. The original had none, so a single request could fill
/// the disk.
fn max_upload_bytes() -> usize {
    std::env::var("EZBASE_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(64 * 1024 * 1024)
}

async fn load_metadata(state: &AppState, id: &str) -> Option<Map<String, Value>> {
    state.store.client().get_doc(names::SYS_FILES, id).await.ok().flatten()
}

fn public_metadata(mut doc: Map<String, Value>) -> Value {
    doc.remove("_rev");
    Value::Object(doc)
}

// ---------------------------------------------------------------------------
// upload
// ---------------------------------------------------------------------------

async fn upload(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> ApiResult<ApiOk<Value>> {
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut file_name: Option<String> = None;
    let mut blob_descriptor: Option<Value> = None;
    let mut is_blob = false;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?
    {
        match field.name().unwrap_or_default() {
            "isBlobFile" => {
                is_blob = true;
                let _ = field.text().await;
            }
            "file" => {
                let name = field.file_name().map(str::to_string);
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|err| ApiError::internal(err.to_string()))?;

                if bytes.len() > max_upload_bytes() {
                    return Err(ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "File exceeds the maximum upload size",
                    ));
                }

                match name {
                    Some(name) => {
                        file_name = Some(name);
                        file_bytes = Some(bytes.to_vec());
                    }
                    // The blob path sends `file` as a JSON string describing an
                    // already-uploaded object rather than as a file part.
                    None => {
                        blob_descriptor = serde_json::from_slice(&bytes).ok();
                    }
                }
            }
            _ => {}
        }
    }

    if is_blob {
        // Blob storage is disabled, so there is nothing to register. The
        // original would have written a metadata record pointing at an Azure
        // URL supplied by the client.
        let _ = blob_descriptor;
        return Err(ApiError::internal("Blob storage is not enabled"));
    }

    let (Some(bytes), Some(original_name)) = (file_bytes, file_name) else {
        return Err(ApiError::internal("No file provided in the `file` field"));
    };

    let id = crate::store::couch::store::nedb_style_id()
        .to_lowercase()
        .chars()
        .take(16)
        .collect::<String>();

    let extension = files::extension_of(&original_name);
    let stored_name = if extension.is_empty() {
        id.clone()
    } else {
        format!("{id}.{extension}")
    };

    if !files::is_safe_stored_name(&stored_name) {
        return Err(ApiError::internal("Invalid file name"));
    }

    let directory = files::upload_dir();
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    let written = bytes.len() as u64;
    tokio::fs::write(directory.join(&stored_name), &bytes)
        .await
        .map_err(|_| ApiError::internal("Failed to write file to disk"))?;

    let application_url = state.config.application_url().await;
    let link = format!(
        "{}/api/files?file_name={}",
        application_url.trim_end_matches('/'),
        urlencoding::encode(&stored_name)
    );

    let metadata = files::create_metadata(
        &link,
        &original_name,
        &stored_name,
        &id,
        written,
        LOCAL_STORAGE,
    );

    state
        .store
        .client()
        .put_doc(names::SYS_FILES, &id, &metadata)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;

    ok(json!(id))
}

// ---------------------------------------------------------------------------
// download
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct FileNameParam {
    file_name: Option<String>,
}

/// `GET /api/files?file_name=...`.
///
/// The original resolved `./files/${file_name}` from the raw query parameter,
/// so `?file_name=../.env` served whatever the process could read -- including
/// the file holding `USER_AUTH_KEY`, which is enough to mint an admin token.
/// The name is validated before it touches the filesystem.
async fn download(
    UrlQuery(params): UrlQuery<FileNameParam>,
) -> Result<Response, ApiError> {
    let Some(file_name) = params.file_name else {
        return Err(ApiError::not_found("File does not exist"));
    };

    if !files::is_safe_stored_name(&file_name) {
        return Err(ApiError::not_found("File does not exist"));
    }

    let path = files::upload_dir().join(&file_name);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::not_found("File does not exist"))?;

    let mime = mime_guess::from_path(&file_name)
        .first_raw()
        .unwrap_or("application/octet-stream");

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        mime.parse().unwrap_or(header::HeaderValue::from_static("application/octet-stream")),
    );

    Ok((headers, Body::from(bytes)).into_response())
}

#[derive(Deserialize)]
struct IdParam {
    id: Option<String>,
}

/// Base64 of the file's bytes.
async fn file_content(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<IdParam>,
) -> ApiResult<ApiOk<Value>> {
    let Some(id) = params.id else {
        return Err(ApiError::not_found("File does not exist"));
    };

    let Some(metadata) = load_metadata(&state, &id).await else {
        return Err(ApiError::not_found("File does not exist"));
    };

    let storage = metadata.get("storageType").and_then(Value::as_str).unwrap_or("");
    let stored_name = metadata
        .get("stored_name")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match storage {
        LOCAL_STORAGE => {
            if !files::is_safe_stored_name(stored_name) {
                return Err(ApiError::internal("Error retrieving the file"));
            }
            let bytes = tokio::fs::read(files::upload_dir().join(stored_name))
                .await
                .map_err(|_| ApiError::internal("Error retrieving the file"))?;
            ok(json!(base64::engine::general_purpose::STANDARD.encode(bytes)))
        }
        BLOB_STORAGE => Err(ApiError::internal("Blob storage is not enabled")),
        _ => Err(ApiError::not_found("File does not exist")),
    }
}

async fn file_url(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<IdParam>,
) -> ApiResult<ApiOk<Value>> {
    let Some(id) = params.id else {
        return Err(ApiError::not_found("File does not exist"));
    };
    let Some(metadata) = load_metadata(&state, &id).await else {
        return Err(ApiError::not_found("File does not exist"));
    };
    ok(metadata.get("link").cloned().unwrap_or(Value::Null))
}

async fn file_metadata(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<IdParam>,
) -> ApiResult<ApiOk<Value>> {
    let Some(id) = params.id else {
        return Err(ApiError::not_found("File does not exist"));
    };
    let Some(metadata) = load_metadata(&state, &id).await else {
        return Err(ApiError::not_found("File does not exist"));
    };
    ok(public_metadata(metadata))
}

/// `GET /api/files/list`.
///
/// The original read every JSON sidecar in `./files-metadata` on each call.
/// Metadata lives in `ezsys_files` now, so this is a single query.
async fn list_files(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    let request = crate::store::couch::FindRequest {
        selector: json!({}),
        limit: Some(10_000),
        ..Default::default()
    };

    let response = state
        .store
        .client()
        .find(names::SYS_FILES, &request)
        .await
        .map_err(|_| ApiError::soft("Error Listing files"))?;

    ok(Value::Array(
        response.docs.into_iter().map(public_metadata).collect(),
    ))
}

async fn delete_file(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ApiOk<Value>> {
    let Some(metadata) = load_metadata(&state, &id).await else {
        return Err(ApiError::soft("Error deleting the file"));
    };

    let storage = metadata.get("storageType").and_then(Value::as_str).unwrap_or("");
    if storage == BLOB_STORAGE {
        return Err(ApiError::soft("Blob storage is not enabled"));
    }

    if let Some(stored_name) = metadata.get("stored_name").and_then(Value::as_str)
        && files::is_safe_stored_name(stored_name)
    {
        let _ = tokio::fs::remove_file(files::upload_dir().join(stored_name)).await;
    }

    if let Some(rev) = metadata.get("_rev").and_then(Value::as_str) {
        state
            .store
            .client()
            .delete_doc(names::SYS_FILES, &id, rev)
            .await
            .map_err(|_| ApiError::soft("Error deleting the file"))?;
    }

    ok(json!(format!("Deletion of the file with id {id} successful")))
}

// ---------------------------------------------------------------------------
// blob storage (stubbed)
// ---------------------------------------------------------------------------

/// `GET /api/files/file_settings`.
///
/// The original returned the whole `blobStorage` config -- account key,
/// connection string and account SAS token -- to any caller. The stub returns
/// the same shape with empty credentials.
async fn file_settings(State(state): State<AppState>) -> ApiResult<ApiOk<Value>> {
    ok(state.blob.settings().await)
}

#[derive(Deserialize)]
struct SasParams {
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    permission: Option<String>,
    #[serde(default)]
    timerange: Option<String>,
}

/// `POST /api/files/sas`.
///
/// Returns the original's "blob storage is not enabled" response. In the
/// original this route would mint a write-capable SAS URL for any blob name a
/// caller supplied, without authentication.
async fn sas(
    State(state): State<AppState>,
    UrlQuery(params): UrlQuery<SasParams>,
) -> ApiResult<ApiOk<Value>> {
    let file = params.file.unwrap_or_else(|| "nonamefile".into());
    let permission = params.permission.unwrap_or_else(|| "w".into());
    let minutes = params
        .timerange
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(10);

    match state.blob.sas_url(&file, &permission, minutes).await {
        Ok(url) => ok(json!({ "error": false, "data": url })),
        // Shape preserved: this route answered `{ error, data }` at the top
        // level rather than through the usual envelope.
        Err(_) => Err(ApiError::soft("Blob storage is not enabled")),
    }
}
