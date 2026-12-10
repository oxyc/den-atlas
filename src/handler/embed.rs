//! Query embeds: the `POST /embed` proxy to den-embed and the embed calls the index routes make.

use super::*;

/// `POST /embed` — the search query-embed proxy. Forwards the JSON body (`{"text":"…"}`) to den-embed and
/// returns its response verbatim (`{"vector":int8[dims],"dims":Int,"model":String}`). den-atlas never runs
/// the model, so a query embeds through the SAME bge-m3 + int8 quantizer as the corpus (the alignment rule),
/// and den-embed stays internal. Absent `EMBED_URL` ⇒ 503 (dataset serving is unaffected).
pub(super) async fn handle_embed(state: &Arc<AppState>, req: Request) -> Response {
    let started = Instant::now();
    let Some(proxy) = state.embed.as_ref() else {
        return json_response(
            r#"{"error":"embed_unavailable","detail":"search embeds are not configured (EMBED_URL unset)"}"#,
            StatusCode::SERVICE_UNAVAILABLE,
        );
    };
    // Passed on to den-embed, so its log line for this query carries the same id as the app's and ours.
    let rid = request_id(req.headers());
    // A search query is short — cap the body so this can't relay large payloads to the internal service.
    // Keep the body-class permit until an embed slot belongs to this request. Otherwise a fast producer wave
    // could leave arbitrarily many completed bodies queued in front of the proxy's four permits.
    let (body, body_permit) = match body_bytes_held(state, req, 64 * 1024).await {
        Ok(body) => body,
        Err(error) => {
            return body_error(error, || json_response(r#"{"error":"bad_request"}"#, StatusCode::BAD_REQUEST))
        }
    };
    // Bounded, with a deadline — an unauthenticated public POST must not be able to open as many
    // concurrent model invocations as a client cares to make, and a queue without a deadline is just
    // a slower way of failing.
    let Ok(Ok(_permit)) =
        tokio::time::timeout(crate::EMBED_WAIT, proxy.inflight.clone().acquire_owned()).await
    else {
        // As long again as it just waited for a slot.
        return unavailable_response(
            r#"{"error":"embed_busy","detail":"too many concurrent embeds; retry shortly"}"#,
            crate::EMBED_WAIT,
        );
    };
    drop(body_permit);
    let upstream = Instant::now();
    let resp = match proxy.call("/embed", body, rid.as_deref()).await {
        Ok(resp) => {
            let status = resp.status;
            // den-embed's own wait hint, when it gives one, reaches the client.
            let retry_after = resp.headers.get(header::RETRY_AFTER).cloned();
            let mut out = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                // A POST proxy of per-query vectors — never let a heuristic/intermediary cache these.
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::from(resp.body))
                .unwrap();
            if let Some(value) = retry_after {
                out.headers_mut().insert(header::RETRY_AFTER, value);
            }
            out
        }
        Err(e) => {
            crate::util::log_throttled!("embed upstream error: {e}");
            json_response(r#"{"error":"embed_upstream_failed"}"#, StatusCode::BAD_GATEWAY)
        }
    };
    with_timing(resp, &format!("embed;dur={}, total;dur={}", ms(upstream.elapsed()), ms(started.elapsed())))
}

/// Embed text through den-embed the way `/embed` does — the corpus's own model and quantiser — under the same
/// permits and deadline, answered from `embed_memo` when this text was embedded for this dataset's space
/// already. Only a vector as wide as the dataset's is kept, so a den-embed answering in another width is asked
/// again rather than remembered.
pub(super) async fn embed_query(state: &AppState, text: &str) -> Result<Vec<i8>, String> {
    let key = state.dataset.as_ref().map(|ds| {
        (crate::cache::EmbedMemo::key(&ds.meta.semantic_query_space(), text), ds.meta.dims as usize)
    });
    if let Some(vector) = key.as_ref().and_then(|(key, _)| state.embed_memo.get(key)) {
        return Ok(vector);
    }
    let vector = embed_upstream(state, text).await?;
    if let Some((key, dims)) = key {
        if vector.len() == dims {
            state.embed_memo.put(key, vector.clone());
        }
    }
    Ok(vector)
}

/// One den-embed call, never from the memo.
async fn embed_upstream(state: &AppState, text: &str) -> Result<Vec<i8>, String> {
    #[derive(serde::Deserialize)]
    struct Embedded {
        vector: Vec<i8>,
    }
    let proxy = state.embed.as_ref().ok_or("EMBED_URL is unset")?;
    let _permit = tokio::time::timeout(crate::EMBED_WAIT, proxy.inflight.clone().acquire_owned())
        .await
        .map_err(|_| "den-embed is busy")?
        .map_err(|_| "den-embed permits are closed")?;
    let body = serde_json::to_vec(&serde_json::json!({ "text": text })).map_err(|e| e.to_string())?;
    let resp = proxy.call("/embed", body.into(), None).await.map_err(|e| format!("den-embed: {e}"))?;
    if !resp.status.is_success() {
        return Err(format!("den-embed answered HTTP {}", resp.status));
    }
    serde_json::from_slice::<Embedded>(&resp.body)
        .map(|embedded| embedded.vector)
        .map_err(|e| format!("den-embed body: {e}"))
}

/// One bounded den-embed batch. Library coverage is one model batch rather than 32 requests competing for the
/// same four permits (and timing out in their own queue), while still sharing one permit with interactive search.
pub(super) async fn embed_batch_upstream(state: &AppState, texts: &[String]) -> Result<Vec<Vec<i8>>, String> {
    #[derive(serde::Deserialize)]
    struct Embedded {
        vectors: Vec<Vec<i8>>,
    }
    let proxy = state.embed.as_ref().ok_or("EMBED_URL is unset")?;
    let _permit = tokio::time::timeout(crate::EMBED_WAIT, proxy.inflight.clone().acquire_owned())
        .await
        .map_err(|_| "den-embed is busy")?
        .map_err(|_| "den-embed permits are closed")?;
    let body = serde_json::to_vec(&serde_json::json!({ "texts": texts })).map_err(|e| e.to_string())?;
    let resp =
        proxy.call("/embed/batch", body.into(), None).await.map_err(|e| format!("den-embed batch: {e}"))?;
    if !resp.status.is_success() {
        return Err(format!("den-embed batch answered HTTP {}", resp.status));
    }
    serde_json::from_slice::<Embedded>(&resp.body)
        .map(|embedded| embedded.vectors)
        .map_err(|e| format!("den-embed batch body: {e}"))
}

/// Wake den-embed as the indexes load on a query, which with the indexes loaded at start (`load_at_start`) is
/// only a query that beat that load; the search that comes next would wait on den-embed's model otherwise.
pub(super) fn warm_embed(state: &Arc<AppState>) {
    if state.embed.is_none() {
        return;
    }
    let state = Arc::clone(state);
    // Past the memo: a remembered "warm" would wake nothing.
    tokio::spawn(async move {
        if let Err(e) = embed_upstream(&state, "warm").await {
            eprintln!("den-embed warm-up failed: {e}");
        }
    });
}
