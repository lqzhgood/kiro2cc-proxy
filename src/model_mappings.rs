use axum::{
    Json,
    body::{Body, Bytes, to_bytes},
    extract::{FromRequest, Request},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    source: String,
    target: String,
    enabled: bool,
}

static PATH: OnceLock<PathBuf> = OnceLock::new();
static RULES: RwLock<Vec<Rule>> = RwLock::new(Vec::new());
tokio::task_local! { pub(crate) static SOURCE: String; }

pub fn requested_model() -> Option<String> {
    SOURCE.try_with(Clone::clone).ok()
}

fn valid(rules: &[Rule]) -> bool {
    let mut seen = HashSet::new();
    rules.iter().all(|r| {
        r.source != r.target
            && seen.insert(&r.source)
            && [&r.source, &r.target].iter().all(|id| {
                !id.is_empty() && id.trim() == id.as_str() && !id.chars().any(char::is_control)
            })
    })
}

pub fn init(config: &Path) {
    let path = config.with_file_name("model-mappings.json");
    let rules: Vec<Rule> = match std::fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data).expect("invalid model-mappings.json"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => panic!("cannot read model-mappings.json: {e}"),
    };
    assert!(valid(&rules), "invalid rules in model-mappings.json");
    PATH.set(path).unwrap();
    *RULES.write().unwrap() = rules;
}

pub async fn list() -> Json<Vec<Rule>> {
    Json(RULES.read().unwrap().clone())
}

#[derive(Deserialize)]
pub struct Update {
    previous: Vec<Rule>,
    rules: Vec<Rule>,
}

pub async fn save(Json(update): Json<Update>) -> Result<StatusCode, StatusCode> {
    if !valid(&update.rules) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut current = RULES.write().unwrap();
    if *current != update.previous {
        return Err(StatusCode::CONFLICT);
    }
    let path = PATH.get().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    crate::common::fs::atomic_write(path, &serde_json::to_vec_pretty(&update.rules).unwrap())
        .map_err(|e| {
            tracing::error!("saving model mappings: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    *current = update.rules;
    Ok(StatusCode::NO_CONTENT)
}

// Only replace the root model token. Preserve message bytes, tool arguments and numbers.
fn rewrite(data: &[u8], rules: &[Rule]) -> Option<(String, Body)> {
    #[derive(Deserialize)]
    struct Input<'a> {
        #[serde(borrow)]
        model: &'a RawValue,
    }
    let raw = serde_json::from_slice::<Input>(data).ok()?.model.get();
    let source: String = serde_json::from_str(raw).ok()?;
    let rule = rules.iter().find(|r| r.enabled && r.source == source)?;
    let start = raw.as_ptr() as usize - data.as_ptr() as usize;
    let mut out = Vec::with_capacity(data.len() + rule.target.len());
    out.extend_from_slice(&data[..start]);
    serde_json::to_writer(&mut out, &rule.target).unwrap();
    out.extend_from_slice(&data[start + raw.len()..]);
    Some((source, Body::from(out)))
}

pub async fn apply(req: Request, next: Next) -> Response {
    if req.method() != axum::http::Method::POST || !RULES.read().unwrap().iter().any(|r| r.enabled)
    {
        return next.run(req).await;
    }
    let (mut parts, body) = req.into_parts();
    let data = match Bytes::from_request(Request::from_parts(parts.clone(), body), &()).await {
        Ok(data) => data,
        Err(e) => return e.into_response(),
    };
    let mapped = rewrite(&data, &RULES.read().unwrap());
    let Some((source, body)) = mapped else {
        return next.run(Request::from_parts(parts, Body::from(data))).await;
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    SOURCE
        .scope(source.clone(), async move {
            let response = next.run(Request::from_parts(parts, body)).await;
            if !response.status().is_success() {
                return response;
            }
            let (mut parts, body) = response.into_parts();
            let kind = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let body = if kind.starts_with("text/event-stream") {
                events(body, source)
            } else if kind.starts_with("application/json") {
                match to_bytes(body, usize::MAX).await {
                    Ok(data) => {
                        Body::from(restore(&data, &source).map(Bytes::from).unwrap_or(data))
                    }
                    Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
                }
            } else {
                return Response::from_parts(parts, body);
            };
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, body)
        })
        .await
}

fn restore(data: &[u8], source: &str) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(data).ok()?;
    let mut changed = false;
    for path in ["/model", "/message/model", "/response/model"] {
        if let Some(field) = value.pointer_mut(path).filter(|v| v.is_string()) {
            *field = Value::String(source.to_owned());
            changed = true;
        }
    }
    changed.then(|| serde_json::to_vec(&value).unwrap())
}

fn events(body: Body, source: String) -> Body {
    let mut input = body.into_data_stream();
    let mut pending = bytes::BytesMut::new();
    // Usage accounting runs while polling the response, after the handler returns.
    Body::from_stream(stream::poll_fn(move |cx| {
        SOURCE.sync_scope(source.clone(), || {
            use std::task::Poll;
            loop {
                match input.poll_next_unpin(cx) {
                    Poll::Ready(Some(Ok(chunk))) => {
                        pending.extend_from_slice(&chunk);
                        let Some(end) = pending.iter().rposition(|b| *b == b'\n') else {
                            continue;
                        };
                        let lines = pending.split_to(end + 1);
                        let mut out = Vec::with_capacity(lines.len());
                        for line in lines.split_inclusive(|b| *b == b'\n') {
                            if let Some(data) = line.strip_prefix(b"data:")
                                && let Some(json) = restore(data, &source)
                            {
                                out.extend_from_slice(b"data: ");
                                out.extend(json);
                                out.push(b'\n');
                            } else {
                                out.extend_from_slice(line)
                            }
                        }
                        return Poll::Ready(Some(Ok(Bytes::from(out))));
                    }
                    Poll::Ready(None) if !pending.is_empty() => {
                        return Poll::Ready(Some(Ok(pending.split().freeze())));
                    }
                    other => return other,
                }
            }
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn exact_once_and_stream() {
        let mut rules = vec![
            Rule {
                source: "a".into(),
                target: "b".into(),
                enabled: true,
            },
            Rule {
                source: "b".into(),
                target: "c".into(),
                enabled: true,
            },
        ];
        assert!(valid(&rules));
        let (_, body) = rewrite(br#"{"model":"a","input":{"model":"a"}}"#, &rules).unwrap();
        assert_eq!(
            to_bytes(body, 100).await.unwrap(),
            r#"{"model":"b","input":{"model":"a"}}"#
        );
        assert!(rewrite(br#"{"model":"a-thinking"}"#, &rules).is_none());
        rules[0].enabled = false;
        assert!(rewrite(br#"{"model":"a"}"#, &rules).is_none());
        rules.push(rules[0].clone());
        assert!(!valid(&rules));
        let chunks = [
            b"data: {\"response\":{".as_slice(),
            b"\"model\":\"b\"}}\n\ndata: [DONE]\n\n",
        ];
        let body = Body::from_stream(stream::iter(chunks.map(Ok::<_, std::io::Error>)));
        assert_eq!(
            to_bytes(events(body, "a".into()), 200).await.unwrap(),
            "data: {\"response\":{\"model\":\"a\"}}\n\ndata: [DONE]\n\n"
        );
    }

    #[tokio::test]
    async fn save_and_route() {
        use axum::{Router, middleware, routing::post};
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        init(&dir.join("config.json"));
        let rules = vec![Rule {
            source: "test-source-id".into(),
            target: "test-target-id".into(),
            enabled: true,
        }];
        let update = || {
            Json(Update {
                previous: vec![],
                rules: rules.clone(),
            })
        };
        assert_eq!(save(update()).await, Ok(StatusCode::NO_CONTENT));
        assert_eq!(save(update()).await, Err(StatusCode::CONFLICT));
        let file = dir.join("model-mappings.json");
        assert_eq!(
            serde_json::from_slice::<Vec<Rule>>(&std::fs::read(&file).unwrap()).unwrap(),
            rules
        );
        let app=Router::new().route("/",post(|Json(body):Json<Value>|async move{
            Json(serde_json::json!({"model":body["model"],"seen":body["model"],"logged":requested_model()}))
        })).layer(middleware::from_fn(apply));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result: Value = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{addr}/"))
            .json(&serde_json::json!({"model":"test-source-id"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        server.abort();
        RULES.write().unwrap().clear();
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!(
            result,
            serde_json::json!({"model":"test-source-id","seen":"test-target-id","logged":"test-source-id"})
        );
    }
}
