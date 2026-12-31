use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{header, StatusCode as Code},
    middleware::{self, Next},
    response::{Html, Response},
    routing::{get, patch, post},
    Json, Router,
};
use fuguang_core::*;
use serde_json::{json, Value};
use std::{
    env, fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};
type App = Arc<Data>;
struct Data {
    db: Mutex<Db>,
    dir: PathBuf,
    token: String,
    images: tokio::sync::Semaphore,
}
type R<T> = Result<T, Code>;
async fn work<T: Send + 'static>(f: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> R<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .map_err(|e| {
            eprintln!("{e}");
            Code::BAD_REQUEST
        })
}
async fn auth(State(s): State<App>, req: Request, next: Next) -> R<Response> {
    if req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|x| x.to_str().ok())
        != Some(&format!("Bearer {}", s.token))
    {
        return Err(Code::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct Filter {
    since: Option<i64>,
    q: String,
    tag: String,
    limit: Option<usize>,
}
async fn list(State(s): State<App>, Query(f): Query<Filter>) -> R<Json<Vec<Note>>> {
    work(move || {
        Ok(Json(s.db.lock().unwrap().page(
            f.since,
            &f.q,
            &f.tag,
            false,
            f.limit.map_or(-1, |v| v.min(1000) as i64),
        )?))
    })
    .await
}
async fn write(State(s): State<App>, Json(mut n): Json<Note>) -> R<Json<Note>> {
    work(move || {
        n.normalize()?;
        // 本地未同步的图片也允许直接删除，墓碑不要求上传附件。
        if n.deleted_at.is_none() {
            for p in n.image_path.iter().chain(n.thumb_path.iter()) {
                anyhow::ensure!(s.dir.join(p).is_file())
            }
        }
        if n.updated_at == 0 {
            n.hashtags()
        }
        Ok(Json(s.db.lock().unwrap().save(n, false, true)?))
    })
    .await
}
async fn update(
    State(s): State<App>,
    Path(key): Path<String>,
    Json(v): Json<Value>,
) -> R<Json<Note>> {
    work(move || {
        let db = s.db.lock().unwrap();
        let mut n = db.get(&key)?;
        if let Some(x) = v.get("status") {
            n.status = serde_json::from_value(x.clone())?
        }
        if let Some(x) = v.get("tags") {
            n.tags = serde_json::from_value(x.clone())?
        }
        if let Some(x) = v.get("reflection") {
            n.reflection = serde_json::from_value(x.clone())?
        }
        if v["delete"] == true {
            n.deleted_at = Some(now())
        }
        Ok(Json(db.save(n, false, true)?))
    })
    .await
}
async fn remove(s: State<App>, k: Path<String>) -> R<Json<Note>> {
    update(s, k, Json(json!({"delete":true}))).await
}
async fn upload(State(s): State<App>, mut m: Multipart) -> R<Json<Value>> {
    // 串行解码，限制小服务器的峰值内存。
    let _permit = s.images.acquire().await.unwrap();
    let mut n = Note {
        source_device: "mobile_screenshot".into(),
        ..Default::default()
    };
    let mut file = None;
    let mut collect = false;
    while let Some(f) = m.next_field().await.map_err(|_| Code::BAD_REQUEST)? {
        match f.name().unwrap_or("") {
            "file" => file = Some(f.bytes().await.map_err(|_| Code::BAD_REQUEST)?),
            "content" => n.content = f.text().await.map_err(|_| Code::BAD_REQUEST)?,
            "source_device" => n.source_device = f.text().await.map_err(|_| Code::BAD_REQUEST)?,
            "collect" => collect = true,
            _ => (),
        }
    }
    let bytes = file.ok_or(Code::BAD_REQUEST)?;
    let state = s.clone();
    work(move || {
        let (a, b) = pictures(&bytes, &state.dir)?;
        if collect {
            n.image_path = Some(a);
            n.thumb_path = Some(b);
            n.hashtags();
            return Ok(Json(json!(state
                .db
                .lock()
                .unwrap()
                .save(n, false, true)?)));
        }
        Ok(Json(json!({"image_path":a,"thumb_path":b})))
    })
    .await
}
async fn read(State(s): State<App>, Path(p): Path<String>) -> R<impl axum::response::IntoResponse> {
    if !asset(&p) {
        return Err(Code::NOT_FOUND);
    }
    Ok((
        [(header::CONTENT_TYPE, "image/webp")],
        tokio::fs::read(s.dir.join(p))
            .await
            .map_err(|_| Code::NOT_FOUND)?,
    ))
}
fn app(root: PathBuf, token: String) -> anyhow::Result<Router> {
    fs::create_dir_all(root.join("assets"))?;
    let state = Arc::new(Data {
        db: Mutex::new(Db::open(root.join("notes.sqlite"))?),
        dir: root.join("assets"),
        token,
        images: tokio::sync::Semaphore::new(1),
    });
    Ok(Router::new()
        .route("/notes", get(list).post(write))
        .route("/notes/{id}", patch(update).delete(remove))
        .route("/upload", post(upload))
        .route("/assets/{file}", get(read))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
        .route("/", get(|| async { Html(include_str!("index.html")) }))
        .route(
            "/manifest.json",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/manifest+json")],
                    include_str!("manifest.json"),
                )
            }),
        )
        .route(
            "/sw.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/javascript")],
                    include_str!("sw.js"),
                )
            }),
        )
        .route(
            "/icon.png",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    include_bytes!("icon.png").as_slice(),
                )
            }),
        ))
}
#[tokio::main(worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let dir = PathBuf::from(env::var("FUGUANG_DATA").unwrap_or("data".into()));
    fs::create_dir_all(&dir)?;
    let path = dir.join("token");
    let token = match env::var("FUGUANG_TOKEN") {
        Ok(t) => t,
        _ if path.exists() => fs::read_to_string(path)?,
        _ => {
            let t = id() + &id();
            fs::write(path, &t)?;
            println!("首次 Token = {t}");
            t
        }
    };
    anyhow::ensure!(!token.trim().is_empty());
    let listener =
        tokio::net::TcpListener::bind(env::var("FUGUANG_BIND").unwrap_or("127.0.0.1:8787".into()))
            .await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(listener, app(dir, token.trim().into())?).await?;
    Ok(())
}

#[tokio::test]
async fn api() -> anyhow::Result<()> {
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;
    let dir = tempfile::tempdir()?;
    let a = app(dir.path().into(), "key".into())?;
    assert_eq!(
        a.clone()
            .oneshot(Request::builder().uri("/notes").body(Body::empty())?)
            .await?
            .status(),
        401
    );
    let call = |method: &str, url: &str, ct: &str, b: Vec<u8>| {
        let router = a.clone();
        let req = Request::builder()
            .method(method)
            .uri(url)
            .header("Authorization", "Bearer key")
            .header("Content-Type", ct)
            .body(Body::from(b))
            .unwrap();
        async move {
            let r = router.oneshot(req).await.unwrap();
            assert_eq!(r.status(), 200);
            serde_json::from_slice::<Value>(&to_bytes(r.into_body(), 100000).await.unwrap())
                .unwrap()
        }
    };
    let mut b=b"--xx\r\nContent-Disposition: form-data; name=\"collect\"\r\n\r\n1\r\n--xx\r\nContent-Disposition: form-data; name=\"file\"; filename=\"i.png\"\r\n\r\n".to_vec();
    b.extend(include_bytes!("icon.png"));
    b.extend(b"\r\n--xx--\r\n");
    let n = call("POST", "/upload", "multipart/form-data; boundary=xx", b).await;
    assert!(dir
        .path()
        .join("assets")
        .join(n["thumb_path"].as_str().unwrap())
        .exists());
    let url = format!("/notes/{}", n["id"].as_str().unwrap());
    call(
        "PATCH",
        &url,
        "application/json",
        br#"{"tags":["ok"]}"#.to_vec(),
    )
    .await;
    assert_eq!(
        call("GET", "/notes?tag=ok", "text/plain", vec![]).await[0]["id"],
        n["id"]
    );
    call("DELETE", &url, "text/plain", vec![]).await;
    assert!(call("GET", "/notes?since=0", "text/plain", vec![]).await[0]["deleted_at"].is_number());
    let tombstone = json!({"image_path":format!("{}.webp",id()),"deleted_at":now()});
    let deleted = call(
        "POST",
        "/notes",
        "application/json",
        serde_json::to_vec(&tombstone)?,
    )
    .await;
    assert_eq!(deleted["deleted_at"], tombstone["deleted_at"]);
    Ok(())
}
