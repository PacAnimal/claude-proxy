//! The HTTP server: Anthropic's Messages API in front of an OpenAI-compatible upstream.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use futures::FutureExt;
use serde_json::json;

use crate::anthropic::{CountTokensRequest, MessagesRequest, Reply, Usage};
use crate::config::Config;
use crate::convert;
use crate::error::{self, ProxyError};
use crate::hedge;
use crate::judge::{self, Judge};
use crate::requestlog::RequestLog;
use crate::response;
use crate::route::{self, Kind};
use crate::search::{self, WebSearch};
use crate::stream::{self, Review};
use crate::tokens;
use crate::upstream::{ChunkStream, Upstream};

/// Claude Code sends whole conversations, screenshots included
const MAX_BODY_BYTES: usize = 512 * 1024 * 1024;

pub struct App {
    pub config: Config,
    pub upstream: Upstream,
    pub judge: Option<Judge>,
    pub search: Option<WebSearch>,
}

impl App {
    pub fn new(config: Config) -> anyhow::Result<Self> {
        let upstream = Upstream::new(&config.upstream.base_url, &config.upstream.api_key)?;
        let judge = config.judge.clone().map(|j| Judge { config: j, upstream: upstream.clone(), policy: config.classifier.hedge() });
        let search = config.web_search.clone().map(|s| WebSearch { config: s, upstream: upstream.clone() });
        Ok(Self { config, upstream, judge, search })
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(|| async { axum::Json(json!({"message": "claude-proxy"})) }))
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(app)
}

fn parse<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ProxyError> {
    serde_json::from_slice(body).map_err(|e| ProxyError::new(400, format!("invalid request: {e}")))
}

async fn count_tokens(body: Bytes) -> Response {
    match parse::<CountTokensRequest>(&body) {
        Ok(request) => {
            let count = tokens::estimate(&request);
            tracing::info!("count 200 msgs={} tools={} tokens={count}", request.messages.len(), request.tools.as_ref().map_or(0, Vec::len));
            axum::Json(json!({"input_tokens": count})).into_response()
        }
        Err(e) => e.into_response(),
    }
}

async fn messages(State(app): State<Arc<App>>, body: Bytes) -> Response {
    let request: MessagesRequest = match parse(&body) {
        Ok(request) => request,
        Err(e) => {
            error::log("request", &e, 400);
            return e.into_response();
        }
    };
    let kind = Kind::of(&request);
    let model = route::model(&app.config.models, &request.model, kind);
    let shown = match kind.label() {
        Some(label) => format!("{}->{label}:{model}", request.model),
        None => request.model.clone(),
    };
    let tools = request.tools.as_ref().map_or(0, Vec::len);
    let log_kind = match (kind, request.stream) {
        (Kind::WebSearch, _) => "search",
        (_, true) => "stream",
        (_, false) => "call",
    };
    let log = RequestLog::new(log_kind, shown, request.messages.len(), tools);
    let result = if kind == Kind::WebSearch { web_search(&app, request, log.clone()).await } else { answer(app, request, kind, log.clone()).await };
    result.unwrap_or_else(|e| {
        let (status, _) = e.to_anthropic();
        error::log("request", &e, status);
        log.error(status);
        e.into_response()
    })
}

async fn answer(app: Arc<App>, request: MessagesRequest, kind: Kind, log: RequestLog) -> Result<Response, ProxyError> {
    // converting a huge conversation is CPU work; keep it off the async workers
    let converting = app.clone();
    let (request, chat) = tokio::task::spawn_blocking(move || {
        let chat = convert::chat_request(&request, kind, &converting.config);
        (Arc::new(request), chat)
    })
    .await
    .map_err(|e| ProxyError::new(500, format!("conversion failed: {e}")))?;
    let chat = chat?;
    let review = reviewer(&app, &request);

    if request.stream {
        let chunks = first_chunk(app.upstream.stream(&chat).await?).await?;
        let events = stream::events(chunks, request.model.clone(), review, log);
        return Ok(sse_response(Body::from_stream(events)));
    }

    let completion = if kind == Kind::Classifier {
        hedge::hedged(app.config.classifier.hedge(), || app.upstream.complete(&chat)).await?
    } else {
        app.upstream.complete(&chat).await?
    };
    let reply = response::reply(completion);
    let mut body = reply.to_json(&request.model);
    if let Some(review) = review {
        body["safeguard_results"] = review(reply.tool_uses()).await;
    }
    let seqs = request.stop_sequences.as_ref().filter(|s| !s.is_empty()).map(|s| format!(" seqs={}", s.join(","))).unwrap_or_default();
    log.write_with(200, reply.usage, &reply.stop_reason, &format!(" max={}{seqs}", request.max_tokens));
    Ok(axum::Json(body).into_response())
}

/// The judge's review of a reply's tool calls, if the request asks for one. Without a judge configured, every call
/// gets no verdict, which Claude Code treats as a denial.
fn reviewer(app: &Arc<App>, request: &Arc<MessagesRequest>) -> Option<Review> {
    let context = judge::classifier_context(request)?;
    let judge = app.judge.clone();
    let request = request.clone();
    Some(Box::new(move |calls| {
        async move {
            let verdicts = match judge {
                Some(judge) if !calls.is_empty() => judge.review(&request.messages, &context, calls).await,
                _ => BTreeMap::default(),
            };
            judge::safeguard_results(&verdicts)
        }
        .boxed()
    }))
}

/// How long to wait for the stream's first event. An upstream reports a refusal (prompt too long, bad request) as
/// its first event within a second or two, and as an HTTP error Claude Code acts on it instead of retrying an empty
/// reply forever. Anything slower starts streaming at once, so the client gets headers and pings, not silence.
const FIRST_CHUNK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

async fn first_chunk(mut chunks: ChunkStream) -> Result<ChunkStream, ProxyError> {
    use futures::StreamExt;
    match tokio::time::timeout(FIRST_CHUNK_WAIT, chunks.next()).await {
        Ok(Some(Err(e))) => Err(e),
        Ok(Some(Ok(first))) => Ok(Box::pin(futures::stream::once(async { Ok(first) }).chain(chunks))),
        // ended, or still pending: the timeout dropped only the `next` future, so the stream keeps its place
        Ok(None) | Err(_) => Ok(chunks),
    }
}

async fn web_search(app: &Arc<App>, request: MessagesRequest, log: RequestLog) -> Result<Response, ProxyError> {
    let Some(search) = app.search.clone() else {
        return Err(ProxyError::new(400, "web search is not configured on this proxy"));
    };
    let tool = route::web_search_tool(&request).cloned().expect("a web search request has the tool");
    if !request.stream {
        let reply = search.answer(&request, &tool, &app.config).await?;
        log.write(200, reply.usage, "end_turn");
        return Ok(axum::Json(reply.to_json(&request.model)).into_response());
    }
    let app = app.clone();
    let events = async_stream::stream! {
        let mut pending = log.on_drop(499, Usage::default(), "client_disconnected");
        yield Ok::<_, std::convert::Infallible>(stream::sse(&stream::message_start(&request.model)));
        let answer = async move { search.answer(&request, &tool, &app.config).await }.boxed();
        let mut reply: Option<Result<Reply, ProxyError>> = None;
        let mut waiting = std::pin::pin!(stream::ping_while(answer));
        while let Some(item) = futures::StreamExt::next(&mut waiting).await {
            match item {
                None => yield Ok(stream::sse(&stream::ping())),
                Some(result) => reply = Some(result),
            }
        }
        match reply {
            Some(Ok(reply)) => {
                for event in search::reply_events(&reply) {
                    yield Ok(stream::sse(&event));
                }
                pending.set(200, reply.usage, "end_turn");
                for event in stream::message_end("end_turn", reply.usage, None) {
                    yield Ok(stream::sse(&event));
                }
            }
            Some(Err(e)) => {
                let (status, body) = e.to_anthropic();
                error::log("search", &e, status);
                pending.set(status, Usage::default(), "error");
                yield Ok(stream::sse(&body));
            }
            None => {}
        }
    };
    Ok(sse_response(Body::from_stream(events)))
}

fn sse_response(body: Body) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream"), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}
