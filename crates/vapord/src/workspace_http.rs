//! Authenticated native workspace endpoints. SQLite and plugin evaluation run outside Tokio workers.
use crate::DaemonState;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use std::collections::BTreeMap;
use vapor_proto::{ForumPost, ForumQuestion, ForumSnapshot, ForumThread, ViewNode};
use vapor_store::VaporStore;

pub(crate) fn routes() -> Router<DaemonState> {
    Router::new()
        .route("/v1/ui/pages", get(workspace_pages))
        .route("/v1/ui/pages/{id}", get(workspace_page))
        .route("/v1/ui/session-slots", post(session_slots))
        .route("/v1/facets/{kind}/{id}", get(get_facet).patch(patch_facet))
        .route("/v1/ui/session-visuals", post(session_visuals))
        .route("/v1/history/tasks", get(task_history))
        .route("/v1/forum", get(page))
        .route("/v1/forum/snapshot", get(snapshot))
        .route("/v1/forum/threads", get(threads))
        .route("/v1/forum/search", get(search))
        .route(
            "/v1/search/media",
            post(index_media).layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/v1/forum/posts", post(create_post))
        .route("/v1/forum/questions/{id}/answer", post(answer))
        .route("/v1/blobs/{sha}", get(blob))
        .route("/v1/ml/{capability}", post(ml))
}

type Error = (StatusCode, String);

#[derive(Default, Deserialize)]
struct Scope {
    #[serde(default)]
    project: String,
    thread: Option<String>,
    plugin_id: Option<String>,
    #[serde(alias = "host")]
    host_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRequest {
    host_id: Option<String>,
    before_id: Option<String>,
    before_updated_at: Option<u64>,
    limit: Option<usize>,
    q: Option<String>,
}

async fn task_history(
    State(state): State<DaemonState>,
    Query(input): Query<HistoryRequest>,
) -> Result<Json<vapor_store::HistoryPage>, Error> {
    let invalid = || (StatusCode::BAD_REQUEST, "Invalid history query".into());
    let limit = input.limit.unwrap_or(25);
    let query = input.q.unwrap_or_default();
    if !(1..=50).contains(&limit) || query.len() > 256 {
        return Err(invalid());
    }
    let before = match (input.before_updated_at, input.before_id) {
        (None, None) => None,
        (Some(at), Some(id))
            if at <= i64::MAX as u64
                && !id.is_empty()
                && id.len() <= 2048
                && !id.chars().any(char::is_control) =>
        {
            Some(vapor_store::HistoryCursor {
                updated_at_secs: at.to_string(),
                id,
            })
        }
        _ => return Err(invalid()),
    };
    let scope = Scope {
        host_id: input.host_id,
        ..Scope::default()
    };
    let host = state.host_id().0.clone();
    let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
    stored(state, &scope, move |db| {
        db.task_history(&host, true, before.as_ref(), limit, &terms, |row| {
            vapor_app_core::presenter::matches_query(row, &terms)
        })
    })
    .await
    .map(Json)
}

async fn stored<T: Send + 'static>(
    state: DaemonState,
    scope: &Scope,
    f: impl FnOnce(VaporStore) -> Result<T, String> + Send + 'static,
) -> Result<T, Error> {
    if scope
        .host_id
        .as_deref()
        .is_some_and(|id| id != state.host_id().0)
    {
        return Err((StatusCode::NOT_FOUND, "Unknown host".into()));
    }
    crate::blocking::run(move || {
        let store = state.vapor_store().map_err(|error| error.to_string())?;
        f(store)
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Workspace worker failed".into(),
        )
    })?
    .map_err(|err| match err.as_str() {
        "thread not found" | "question not found" => (StatusCode::NOT_FOUND, err),
        "question already answered" => (StatusCode::CONFLICT, err),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Workspace storage unavailable".into(),
        ),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FacetScope {
    namespace: String,
    host_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FacetUpdate {
    value: serde_json::Value,
}

async fn get_facet(
    State(state): State<DaemonState>,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<FacetScope>,
) -> Result<Json<serde_json::Value>, Error> {
    vapor_store::facets::validate_key(&kind, &id, &query.namespace)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let scope = Scope {
        host_id: query.host_id,
        ..Default::default()
    };
    let value = stored(state, &scope, move |db| {
        db.record_facet(&kind, &id, &query.namespace)
    })
    .await?;
    value
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "No such facet".into()))
}

async fn patch_facet(
    State(state): State<DaemonState>,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<FacetScope>,
    Json(update): Json<FacetUpdate>,
) -> Result<StatusCode, Error> {
    vapor_store::facets::validate_key(&kind, &id, &query.namespace)
        .and_then(|()| vapor_store::facets::validate_value(&update.value))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let scope = Scope {
        host_id: query.host_id,
        ..Default::default()
    };
    stored(state.clone(), &scope, move |db| {
        db.patch_record_facet(
            &kind,
            &id,
            &query.namespace,
            &update.value,
            DaemonState::now_secs().saturating_mul(1000),
        )
    })
    .await?;
    state.sync_wake().notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn workspace_pages(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
) -> Result<Json<Vec<vapor_proto::WorkspacePage>>, Error> {
    stored(state, &scope, |db| crate::plugin_host::workspace_pages(&db))
        .await
        .map(Json)
}

async fn workspace_page(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
    Query(scope): Query<Scope>,
) -> Result<Json<ViewNode>, Error> {
    if !vapor_proto::valid_workspace_page_id(&id) {
        return Err((StatusCode::NOT_FOUND, "Unknown workspace page".into()));
    }
    use crate::plugin_host::WorkspacePageLookup;
    let owner = scope.plugin_id.clone();
    let project = scope.project.clone();
    match stored(state, &scope, move |db| {
        crate::plugin_host::workspace_page(&db, id, owner, &project)
    })
    .await?
    {
        WorkspacePageLookup::Missing => {
            Err((StatusCode::NOT_FOUND, "Unknown workspace page".into()))
        }
        WorkspacePageLookup::OwnerChanged => Err((
            StatusCode::CONFLICT,
            "Page owner changed; reload the catalog".into(),
        )),
        WorkspacePageLookup::Found(node) => Ok(Json(node)),
    }
}

async fn snapshot(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
) -> Result<Json<ForumSnapshot>, Error> {
    let project = scope.project.clone();
    stored(state, &scope, move |db| db.forum_snapshot(&project))
        .await
        .map(Json)
}

async fn threads(
    state: State<DaemonState>,
    scope: Query<Scope>,
) -> Result<Json<Vec<ForumThread>>, Error> {
    Ok(Json(snapshot(state, scope).await?.0.threads))
}

async fn page(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
) -> Result<Json<ViewNode>, Error> {
    let project = scope.project.clone();
    let thread = scope.thread.clone();
    stored(state, &scope, move |db| {
        let mut state =
            serde_json::to_value(db.forum_snapshot(&project)?).map_err(|e| e.to_string())?;
        state["focused_thread_id"] = thread.into();
        crate::plugin_host::plugin_page(&db, "forum", state)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotBatch {
    ids: Vec<String>,
    slots: Vec<String>,
}

async fn session_slots(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
    Json(mut batch): Json<SlotBatch>,
) -> Result<Json<serde_json::Value>, Error> {
    use vapor_proto::UiSlotId;
    if batch.ids.len() > 128
        || batch.slots.len() > UiSlotId::SESSION_SLOTS.len()
        || batch.ids.iter().any(|s| s.is_empty() || s.len() > 256)
        || batch
            .slots
            .iter()
            .any(|s| !UiSlotId::SESSION_SLOTS.contains(&s.as_str()))
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid session slot batch".into()));
    }
    batch.ids.sort();
    batch.ids.dedup();
    batch.slots.sort();
    batch.slots.dedup();
    stored(state, &scope, move |db| {
        let mut rows = Vec::new();
        for id in batch.ids {
            if let Some(task) = db.get_task(&id)? {
                rows.push((id, serde_json::to_value(task).map_err(|e| e.to_string())?));
            }
        }
        if batch.slots.iter().any(|s| s.starts_with("composer.")) {
            rows.push((String::new(), serde_json::json!({"new_draft":true})));
        }
        crate::plugin_host::session_slots(&db, batch.slots, rows)
    })
    .await
    .map(Json)
}

async fn session_visuals(
    State(state): State<DaemonState>,
    Json(ids): Json<Vec<String>>,
) -> Result<Json<BTreeMap<String, ViewNode>>, Error> {
    if ids.len() > 128 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Request up to 128 visible sessions".into(),
        ));
    }
    stored(state, &Scope::default(), move |db| {
        let mut keys = Vec::new();
        let mut rows = Vec::new();
        for id in ids {
            if let Some(task) = db.get_task(&id)? {
                keys.push(id);
                rows.push((
                    serde_json::to_value(task).map_err(|e| e.to_string())?,
                    ViewNode::DefaultSlot,
                ));
            }
        }
        let nodes = crate::plugin_host::plugin_slots(
            &db,
            vapor_proto::UiSlotId::SESSION_ROW_LEADING_VISUAL,
            rows,
        )?;
        Ok(keys.into_iter().zip(nodes).collect())
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
struct PostRequest {
    thread_id: Option<String>,
    #[serde(default)]
    title: String,
    author_label: String,
    body_md: String,
}

async fn create_post(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
    Json(input): Json<PostRequest>,
) -> Result<Json<ForumPost>, Error> {
    if input.body_md.trim().is_empty()
        || input.author_label.trim().is_empty()
        || (input.thread_id.is_none() && scope.project.trim().is_empty())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Supply an author, body and project or thread".into(),
        ));
    }
    let project = scope.project.clone();
    stored(state, &scope, move |db| {
        db.forum_post(
            &project,
            input.thread_id.as_deref(),
            &input.title,
            &input.author_label,
            &input.body_md,
            DaemonState::now_secs(),
        )
        .map(|(_, post)| post)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
struct Answer {
    answer: String,
    #[serde(default)]
    keep_decision: bool,
}

async fn answer(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
    Path(id): Path<String>,
    Json(input): Json<Answer>,
) -> Result<Json<ForumQuestion>, Error> {
    if input.answer.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Supply an answer".into()));
    }
    stored(state, &scope, move |db| {
        db.forum_answer_question(
            &id,
            "owner",
            &input.answer,
            input.keep_decision,
            DaemonState::now_secs(),
        )
        .map(|(q, _)| q)
    })
    .await
    .map(Json)
}

async fn blob(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
    Path(sha): Path<String>,
) -> Result<Response, Error> {
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err((StatusCode::BAD_REQUEST, "Invalid SHA-256".into()));
    }
    let blob = stored(state, &scope, move |db| db.get_blob(&sha))
        .await?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Blob not found".into()))?;
    if blob.mime != "image/png" {
        return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected a PNG".into()));
    }
    Ok(([(CONTENT_TYPE, "image/png")], blob.data).into_response())
}

#[derive(Deserialize)]
struct Search {
    #[serde(alias = "host")]
    host_id: Option<String>,
    #[serde(default)]
    project: String,
    q: String,
    limit: Option<usize>,
}

async fn embed_texts(inputs: &[String], purpose: &str) -> Option<Vec<([i8; 256], [u8; 32])>> {
    let request = serde_json::json!({"inputs":inputs,"dimensions":256,"purpose":purpose});
    local_embeddings(&request, inputs.len(), &[]).await
}

#[cfg(unix)]
async fn local_embeddings(
    request: &serde_json::Value,
    count: usize,
    attachments: &[usize],
) -> Option<Vec<([i8; 256], [u8; 32])>> {
    let res = local_ml("embed", serde_json::to_vec(request).ok()?.into())
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let bytes = axum::body::to_bytes(res.into_body(), 256 * 1024)
        .await
        .ok()?;
    decode_embeddings(&bytes, count, attachments)
}

#[cfg(any(unix, test))]
fn decode_embeddings(
    bytes: &[u8],
    count: usize,
    attachments: &[usize],
) -> Option<Vec<([i8; 256], [u8; 32])>> {
    #[derive(Deserialize)]
    struct Embeddings {
        model_id: String,
        dimensions: usize,
        embeddings: Vec<Item>,
        #[serde(default)]
        embedded_attachment_indices: Vec<usize>,
    }
    #[derive(Deserialize)]
    struct Item {
        vec_int8: Vec<i8>,
        vec_bits_hex: String,
    }
    let reply: Embeddings = serde_json::from_slice(bytes).ok()?;
    if reply.model_id != "embeddinggemma-2"
        || reply.dimensions != 256
        || count != reply.embeddings.len()
        || reply.embedded_attachment_indices != attachments
    {
        return None;
    }
    reply
        .embeddings
        .into_iter()
        .map(|item| {
            let digits = item.vec_bits_hex.as_bytes();
            if digits.len() != 64 {
                return None;
            }
            let mut bits = [0u8; 32];
            for (out, pair) in bits.iter_mut().zip(digits.as_chunks::<2>().0) {
                *out = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
            }
            let vector: [i8; 256] = item.vec_int8.try_into().ok()?;
            if vector.iter().all(|&v| v == 0) {
                return None;
            }
            Some((vector, bits))
        })
        .collect()
}

#[cfg(not(unix))]
async fn local_embeddings(
    _: &serde_json::Value,
    _: usize,
    _: &[usize],
) -> Option<Vec<([i8; 256], [u8; 32])>> {
    None
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MediaDocument {
    title: String,
    #[serde(default)]
    project: String,
    format: String,
}

async fn index_media(
    State(state): State<DaemonState>,
    Query(doc): Query<MediaDocument>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, Error> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    if doc.title.trim().is_empty()
        || doc.title.len() > 256
        || doc.project.len() > 256
        || doc
            .title
            .chars()
            .chain(doc.project.chars())
            .any(char::is_control)
    {
        return Err((StatusCode::BAD_REQUEST, "Invalid title or project".into()));
    }
    let kind = match doc.format.as_str() {
        "image"
            if body.starts_with(b"\x89PNG\r\n\x1a\n") || body.starts_with(&[0xff, 0xd8, 0xff]) =>
        {
            "image"
        }
        "pcm_s16le_mono_16000"
            if (3200..=960000).contains(&body.len()) && body.len().is_multiple_of(2) =>
        {
            "audio"
        }
        _ => {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Expected PNG, JPEG, or 16 kHz mono PCM".into(),
            ));
        }
    };
    let mut hash = Sha256::new();
    hash.update(doc.project.as_bytes());
    hash.update([0]);
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(&body);
    let id = format!("{:x}", hash.finalize());
    let request = serde_json::json!({"inputs":[""], "dimensions":256, "purpose":"document",
        "attachments":[{"input_index":0,"format":doc.format, "data":base64::engine::general_purpose::STANDARD.encode(&body)}]});
    let (vector, bits) = local_embeddings(&request, 1, &[0])
        .await
        .and_then(|mut values| values.pop())
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Local media embedding unavailable".into(),
            )
        })?;
    let response = serde_json::json!({"doc_id":format!("media:{id}"), "kind":kind, "model_id":"embeddinggemma-2"});
    stored(state, &Scope::default(), move |db| {
        db.index_local_media(&id, kind, &doc.project, &doc.title, &vector, &bits)
    })
    .await?;
    Ok(Json(response))
}

async fn search(
    State(state): State<DaemonState>,
    Query(search): Query<Search>,
) -> Result<Json<serde_json::Value>, Error> {
    if search
        .host_id
        .as_deref()
        .is_some_and(|id| id != state.host_id().0)
    {
        return Err((StatusCode::NOT_FOUND, "Unknown host".into()));
    }
    let query = search.q.trim().to_owned();
    let limit = search.limit.unwrap_or(20);
    if query.is_empty() || query.len() > 4096 || !(1..=100).contains(&limit) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Supply a query and a limit between 1 and 100".into(),
        ));
    }
    let embedded = embed_texts(std::slice::from_ref(&query), "query")
        .await
        .and_then(|mut items| items.pop());
    let model = if embedded.is_some() {
        "embeddinggemma-2"
    } else {
        "vapor-hash-256d-v1"
    };
    let hits = stored(state, &Scope::default(), move |db| {
        let project = (!search.project.is_empty()).then_some(search.project.as_str());
        match embedded {
            Some((v, b)) => db.hybrid_search_with_embedding(project, &query, &v, &b, limit),
            None => db.hybrid_search(project, &query, limit),
        }
    })
    .await?;
    Ok(Json(serde_json::json!({"model_id":model,"hits":hits})))
}

#[cfg(target_os = "macos")]
pub async fn index_local_embeddings(
    state: DaemonState,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use std::time::Duration;
    let mut delay = Duration::from_secs(3);
    loop {
        tokio::select! {
            _ = shutdown.changed()=>return,
            _ = tokio::time::sleep(delay)=>{}
        }
        delay = Duration::from_secs(60);
        let jobs = stored(state.clone(), &Scope::default(), |db| {
            db.pending_embeddings(None, 8)
        })
        .await;
        let Ok(jobs) = jobs else { continue };
        if jobs.is_empty() {
            continue;
        }
        let (hashes, text): (Vec<_>, Vec<_>) = jobs.into_iter().unzip();
        let Some(vectors) = embed_texts(&text, "document").await else {
            continue;
        };
        let result = stored(state.clone(), &Scope::default(), move |db| {
            for (hash, (v, b)) in hashes.into_iter().zip(vectors) {
                db.store_local_embedding(&hash, &v, &b)?;
            }
            Ok(())
        })
        .await;
        if result.is_ok() {
            delay = Duration::from_secs(2);
        }
    }
}
/// Forward only supported JSON capabilities to the current user's fixed local service socket.
async fn ml(Path(cap): Path<String>, body: Bytes) -> Result<Response, StatusCode> {
    if !matches!(
        cap.as_str(),
        "embed" | "decide" | "transcribe" | "complete" | "icon"
    ) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(unix)]
    {
        local_ml(&cap, body).await
    }
    #[cfg(not(unix))]
    {
        let _ = body;
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

#[cfg(unix)]
async fn local_ml(cap: &str, body: Bytes) -> Result<Response, StatusCode> {
    let socket = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .join(".local/state/vapor/ml.sock");
    let timeout = match cap {
        "complete" | "decide" => 180,
        _ => 60,
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(timeout),
        ml_request(&socket, cap, body),
    )
    .await
    .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
}

/// Resolve an authorized nameTask model request over the device's local ML socket.
#[cfg(unix)]
pub(crate) async fn ml_title(socket: &std::path::Path, prompt: &str) -> Option<String> {
    static TITLE_CAPACITY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let _permit = tokio::time::timeout(std::time::Duration::from_secs(1), TITLE_CAPACITY.acquire())
        .await
        .ok()?
        .ok()?;
    let request = serde_json::json!({
        "system_prompt": "Write one concise descriptive title for this programming session. Return only the title, in the language of the request.",
        "prompt": prompt.chars().take(1024).collect::<String>(),
        "max_tokens": 22,
        "temperature": 0.1
    });
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        ml_request(
            socket,
            "complete",
            serde_json::to_vec(&request).ok()?.into(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .ok()?;
    let reply: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let title = reply.get("text")?.as_str()?.trim().trim_matches('"');
    if title.chars().any(char::is_control) {
        return None;
    }
    vapor_core::tidy_title(title)
}

#[cfg(not(unix))]
pub(crate) async fn ml_title(_: &std::path::Path, _: &str) -> Option<String> {
    None
}

#[cfg(unix)]
pub(crate) async fn ml_icon(
    socket: &std::path::Path,
    seed: &str,
    title: &str,
) -> Option<crate::plugin_host::GeneratedArt> {
    static IMAGE_CAPACITY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let _permit = tokio::time::timeout(std::time::Duration::from_secs(1), IMAGE_CAPACITY.acquire())
        .await
        .ok()?
        .ok()?;
    use base64::Engine;
    use sha2::{Digest, Sha256};
    #[derive(Deserialize)]
    struct Icon {
        sha256: String,
        png_base64: String,
        width: u16,
        height: u16,
        generator: String,
    }
    let request =
        serde_json::json!({"seed_key":seed,"prompt":title,"provider_slot":0,"size_px":128});
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        ml_request(socket, "icon", serde_json::to_vec(&request).ok()?.into()),
    )
    .await
    .ok()?
    .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = axum::body::to_bytes(response.into_body(), 256 * 1024)
        .await
        .ok()?;
    let icon: Icon = serde_json::from_slice(&bytes).ok()?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(icon.png_base64)
        .ok()?;
    if (icon.width, icon.height) != (128, 128)
        || data.len() > 128 * 1024
        || data.get(..8) != Some(b"\x89PNG\r\n\x1a\n")
        || data.get(12..24) != Some(b"IHDR\0\0\0\x80\0\0\0\x80")
        || format!("{:x}", Sha256::digest(&data)) != icon.sha256
    {
        return None;
    }
    Some(crate::plugin_host::GeneratedArt {
        data,
        facet: serde_json::json!({"icon_sha256":icon.sha256,"generator":icon.generator,"fallback_glyph":"◆","accent_hex":"#e85d2a"}),
    })
}

#[cfg(not(unix))]
pub(crate) async fn ml_icon(
    _: &std::path::Path,
    _: &str,
    _: &str,
) -> Option<crate::plugin_host::GeneratedArt> {
    None
}

#[cfg(unix)]
pub(crate) async fn ml_request(
    socket: &std::path::Path,
    cap: &str,
    body: Bytes,
) -> Result<Response, StatusCode> {
    use http_body_util::{BodyExt, Full, Limited};
    use hyper_util::rt::TokioIo;
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    crate::spawn_background(async move {
        let _ = connection.await;
    });
    let req = hyper::Request::post(format!("/v1/ml/{cap}"))
        .header("host", "localhost")
        .header("connection", "close")
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(body))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let response = sender
        .send_request(req)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let status = response.status();
    let data = Limited::new(response.into_body(), 8 * 1024 * 1024)
        .collect()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
        .to_bytes();
    Ok((
        status,
        [(CONTENT_TYPE, "application/json")],
        Body::from(data),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use vapor_core::RoutingPolicy;

    #[test]
    fn media_requires_the_service_to_acknowledge_that_it_encoded_the_attachment() {
        let mut reply = json!({"model_id":"embeddinggemma-2","dimensions":256,
            "embeddings":[{"vec_int8":vec![1;256],"vec_bits_hex":"ff".repeat(32)}]});
        let text_only = serde_json::to_vec(&reply).unwrap();
        assert!(decode_embeddings(&text_only, 1, &[]).is_some());
        assert!(decode_embeddings(&text_only, 1, &[0]).is_none());
        reply["embedded_attachment_indices"] = json!([0]);
        assert!(decode_embeddings(&serde_json::to_vec(&reply).unwrap(), 1, &[0]).is_some());
    }

    async fn call(app: &Router, path: &str, input: Option<Value>) -> (StatusCode, Bytes) {
        let mut request = Request::builder()
            .uri(path)
            .header("authorization", "Bearer local-test");
        let body = if let Some(value) = input {
            request = request
                .method("POST")
                .header(CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        } else {
            Body::empty()
        };
        let response = app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        (
            response.status(),
            axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn authenticated_workspace_mutations_are_visible_to_other_clients() {
        let state = DaemonState::new(RoutingPolicy::default(), None, None);
        let db = state.vapor_store().unwrap();
        let question = db
            .forum_ask_question(
                "demo",
                vapor_proto::ForumQuestionAudience::Owner,
                "tester",
                "Keep this decision?",
                1,
            )
            .unwrap();
        let app = crate::http::router_with_auth(state, Some("local-test".into()));
        let path = "/v1/forum/posts?project=demo";
        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/forum/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let (status, bytes) = call(
            &app,
            path,
            Some(json!({"title":"Scope","author_label":"owner","body_md":"Initial text"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let post: ForumPost = serde_json::from_slice(&bytes).unwrap();
        let reply = json!({"thread_id":post.thread_id,"author_label":"agent","body_md":"Reply"});
        let (status, bytes) = call(&app, path, Some(reply)).await;
        assert_eq!(status, StatusCode::OK);
        let second: ForumPost = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(second.id, post.id);
        assert_eq!(second.thread_id, post.thread_id);
        let missing = json!({"thread_id":"missing","author_label":"agent","body_md":"Orphan"});
        assert_eq!(
            call(&app, path, Some(missing)).await.0,
            StatusCode::NOT_FOUND
        );
        let answer_path = format!("/v1/forum/questions/{}/answer", question.id);
        let answer = json!({"answer":"Keep it","keep_decision":true});
        assert_eq!(
            call(&app, &answer_path, Some(answer.clone())).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, &answer_path, Some(answer)).await.0,
            StatusCode::CONFLICT
        );
        let (status, bytes) = call(&app, "/v1/forum/snapshot?project=demo", None).await;
        assert_eq!(status, StatusCode::OK);
        let snapshot: ForumSnapshot = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            (
                snapshot.threads.len(),
                snapshot.posts.len(),
                snapshot.decisions.len()
            ),
            (1, 2, 1)
        );
        assert_eq!(snapshot.unanswered_owner_questions, 0);
        assert_eq!(
            call(&app, "/v1/forum/snapshot?host_id=foreign-host", None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "/v1/forum/search?q=hello&host_id=foreign-host", None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let blob = b"test-only PNG bytes";
        let sha = db.put_blob("image/png", blob, 2).unwrap();
        let (status, bytes) = call(&app, &format!("/v1/blobs/{sha}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, blob.as_slice());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_namer_uses_bounded_device_completion() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let path = std::env::temp_dir().join(format!("vapor-title-{}.sock", std::process::id()));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut request = vec![];
            let mut buf = [0; 512];
            while !request.ends_with(b"}") {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0 && request.len() < 4096);
                request.extend_from_slice(&buf[..n]);
            }
            let wire = String::from_utf8(request).unwrap();
            let (header, body) = wire.split_once("\r\n\r\n").unwrap();
            assert!(header.starts_with("POST /v1/ml/complete HTTP/1.1"));
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["max_tokens"], 22);
            assert_eq!(body["prompt"].as_str().unwrap().chars().count(), 1024);
            let result = r#"{"text":"Repair the importer","model_id":"fixture"}"#;
            conn.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{result}",
                    result.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        });
        assert_eq!(
            ml_title(&path, &"x".repeat(2000)).await.as_deref(),
            Some("Repair the importer")
        );
        server.await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_socket_accepts_http_json_and_preserves_model_failure_status() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("vml-{id:x}.sock"));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buf = [0; 256];
            while !received.ends_with(b"{\"inputs\":[\"hello\"]}") {
                let count = stream.read(&mut buf).await.unwrap();
                assert!(count > 0 && received.len() < 2048);
                received.extend_from_slice(&buf[..count]);
            }
            assert!(received.starts_with(b"POST /v1/ml/embed HTTP/1.1\r\n"));
            stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"error\":\"missing\"}").await.unwrap();
        });
        let response = ml_request(
            &path,
            "embed",
            Bytes::from_static(br#"{"inputs":["hello"]}"#),
        )
        .await;
        server.await.unwrap();
        std::fs::remove_file(path).unwrap();
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            br#"{"error":"missing"}"#
        );
    }
}
