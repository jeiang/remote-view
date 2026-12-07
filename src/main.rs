use std::{
    fmt::Write,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use axum::{
    extract::{Request, State},
    http::{header, Method, StatusCode},
    response::{Html, IntoResponse, Response},
    Router,
};
use clap::Parser;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tower::ServiceExt;
use tower_http::services::ServeFile;

mod thumbnails;
use thumbnails::Thumbnails;

/// Serve a directory over HTTP with image/video/audio preview.
#[derive(Parser)]
struct Args {
    /// Directory to serve (defaults to the current directory).
    dir: Option<PathBuf>,
    /// Address to bind. Use 127.0.0.1 for local-only access.
    #[arg(short, long, default_value = "0.0.0.0")]
    bind: String,
    /// Port to listen on.
    #[arg(short, long, default_value_t = 8080)]
    port: u16,
    /// List and serve dotfiles and dot-directories.
    #[arg(long)]
    include_hidden: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Image,
    Video,
    Audio,
    Other,
}

fn kind_of(p: &Path) -> Kind {
    match mime_guess::from_path(p).first() {
        Some(m) => match m.type_().as_str() {
            "image" => Kind::Image,
            "video" => Kind::Video,
            "audio" => Kind::Audio,
            _ => Kind::Other,
        },
        None => Kind::Other,
    }
}

struct Entry {
    name: String,
    is_dir: bool,
    kind: Kind,
}

const SEG: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

fn enc(s: &str) -> String {
    utf8_percent_encode(s, SEG).to_string()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// URL for a list of segments, e.g. ["a","b"] -> "/a/b".
fn url(segs: &[&str]) -> String {
    let mut u = String::new();
    for s in segs {
        u.push('/');
        u.push_str(&enc(s));
    }
    if u.is_empty() {
        u.push('/');
    }
    u
}

/// Decode a request path into safe segments; rejects `..`, absolute and empty-escape tricks.
fn segments(uri_path: &str) -> Option<Vec<String>> {
    let decoded = percent_decode_str(uri_path).decode_utf8().ok()?;
    let mut out = Vec::new();
    for c in Path::new(decoded.as_ref()).components() {
        match c {
            Component::Normal(s) => out.push(s.to_str()?.to_owned()),
            Component::RootDir | Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

struct App {
    root: PathBuf,
    include_hidden: bool,
    thumbnails: Thumbnails,
}

impl App {
    fn resolve(&self, path: &Path) -> Option<PathBuf> {
        let hidden = |relative: &Path| {
            relative.components().any(|c| {
                matches!(c, Component::Normal(name) if name.as_encoded_bytes().starts_with(b"."))
            })
        };
        if !self.include_hidden && hidden(path.strip_prefix(&self.root).ok()?) {
            return None;
        }
        let resolved = path.canonicalize().ok()?;
        let relative = resolved.strip_prefix(&self.root).ok()?;
        (self.include_hidden || !hidden(relative)).then_some(resolved)
    }

    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<Entry>> {
        let mut entries: Vec<Entry> = std::fs::read_dir(dir)?
            .filter_map(|e| {
                let e = e.ok()?;
                let name = e.file_name().into_string().ok()?;
                if !self.include_hidden && name.starts_with('.') {
                    return None;
                }
                let ty = e.file_type().ok()?;
                let ty = if ty.is_symlink() {
                    self.resolve(&e.path())?.metadata().ok()?.file_type()
                } else {
                    ty
                };
                if !ty.is_dir() && !ty.is_file() {
                    return None;
                }
                let kind = if ty.is_dir() {
                    Kind::Other
                } else {
                    kind_of(Path::new(&name))
                };
                Some(Entry {
                    name,
                    is_dir: ty.is_dir(),
                    kind,
                })
            })
            .collect();
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }
}

const CSS: &str = "
*{box-sizing:border-box}
body{margin:0;font:15px system-ui,sans-serif;background:#111;color:#ddd}
a{color:inherit;text-decoration:none}
header{display:flex;gap:.5em;align-items:center;padding:.7em 1em;background:#1b1b1b;position:sticky;top:0;z-index:1;flex-wrap:wrap}
header a{color:#6cf}
header .sp{flex:1}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(180px,1fr));gap:12px;padding:12px}
.card{background:#1b1b1b;border-radius:8px;overflow:hidden;display:flex;flex-direction:column}
.card:hover{background:#262626}
.thumb{height:140px;display:flex;align-items:center;justify-content:center;font-size:48px;background:#0c0c0c}
.thumb img{width:100%;height:100%;object-fit:cover}
.name{padding:.5em .7em;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
header button{background:#262626;color:#ddd;border:1px solid #333;border-radius:6px;padding:.3em .7em;cursor:pointer;font:inherit}
.grid.list{grid-template-columns:1fr;gap:0;padding:0}
.grid.list .card{flex-direction:row;align-items:center;border-radius:0;border-bottom:1px solid #262626}
.grid.list .thumb{height:48px;width:48px;flex-shrink:0;font-size:24px}
.grid.list .name{padding:.4em .7em}
.stage{height:calc(100vh - 46px);display:flex;align-items:center;justify-content:center}
.stage img,.stage video{max-width:100%;max-height:100%}
.stage audio{width:80%}
";

fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{CSS}</style>{body}",
        esc(title)
    ))
}

fn breadcrumbs(segs: &[String]) -> String {
    let mut s = String::from("<a href=\"/\">/</a>");
    for i in 0..segs.len() {
        let parts: Vec<&str> = segs[..=i].iter().map(String::as_str).collect();
        let _ = write!(s, " <a href=\"{}/\">{}</a> /", url(&parts), esc(&segs[i]));
    }
    s
}

fn render_dir(segs: &[String], entries: &[Entry]) -> Html<String> {
    let base: Vec<&str> = segs.iter().map(String::as_str).collect();
    let mut b = format!("<header>{}<span class=sp></span><button id=view-toggle>list</button></header><div class=grid>", breadcrumbs(segs));
    if !segs.is_empty() {
        let up = url(&base[..base.len() - 1]);
        let up = if up == "/" { up } else { format!("{up}/") };
        let _ = write!(b, "<a class=card href=\"{up}\"><div class=thumb>⬆️</div><div class=name>..</div></a>");
    }
    for e in entries {
        let mut p = base.clone();
        p.push(&e.name);
        let raw = url(&p);
        let (href, thumb) = if e.is_dir {
            (format!("{raw}/"), "📁".to_string())
        } else {
            match e.kind {
                Kind::Image | Kind::Video => (
                    format!("{raw}?view"),
                    format!("<img loading=lazy alt=\"\" src=\"{raw}?thumb\">"),
                ),
                Kind::Audio => (format!("{raw}?view"), "🎵".into()),
                Kind::Other => (raw, "📄".into()),
            }
        };
        let _ = write!(
            b,
            "<a class=card href=\"{href}\"><div class=thumb>{thumb}</div><div class=name title=\"{n}\">{n}</div></a>",
            n = esc(&e.name)
        );
    }
    b.push_str("</div><script>const g=document.querySelector('.grid'),b=document.getElementById('view-toggle');const apply=v=>{g.classList.toggle('list',v==='list');b.textContent=v==='list'?'grid':'list';localStorage.setItem('view',v)};apply(localStorage.getItem('view')||'grid');b.addEventListener('click',()=>apply(g.classList.contains('list')?'grid':'list'));</script>");
    page(&format!("/{}", segs.join("/")), &b)
}

fn render_viewer(segs: &[String], siblings: &[Entry]) -> Html<String> {
    let (name, dir) = segs.split_last().expect("file has a name");
    let dir_p: Vec<&str> = dir.iter().map(String::as_str).collect();
    let mut file_p = dir_p.clone();
    file_p.push(name);
    let raw = url(&file_p);

    let media: Vec<&Entry> = siblings.iter().filter(|e| !e.is_dir && e.kind != Kind::Other).collect();
    let idx = media.iter().position(|e| &e.name == name);
    let link = |e: &Entry| {
        let mut p = dir_p.clone();
        p.push(&e.name);
        format!("{}?view", url(&p))
    };
    let prev = idx.and_then(|i| i.checked_sub(1)).map(|i| link(media[i]));
    let next = idx.and_then(|i| media.get(i + 1)).map(|e| link(e));
    let up = if dir_p.is_empty() { "/".to_string() } else { format!("{}/", url(&dir_p)) };

    let nav = |label: &str, id: &str, href: &Option<String>| match href {
        Some(h) => format!("<a id={id} href=\"{h}\">{label}</a>"),
        None => format!("<span style=\"opacity:.3\">{label}</span>"),
    };
    let el = match kind_of(Path::new(name)) {
        Kind::Image => format!("<img src=\"{raw}\">"),
        Kind::Video => format!("<video controls autoplay src=\"{raw}\"></video>"),
        Kind::Audio => format!("<audio controls autoplay src=\"{raw}\"></audio>"),
        Kind::Other => format!("<a href=\"{raw}\">Download</a>"),
    };
    let pos = idx.map(|i| format!("{}/{}", i + 1, media.len())).unwrap_or_default();
    let b = format!(
        "<header><a id=up href=\"{up}\">✕ back</a>{p} <span class=sp>{n} <small>{pos}</small></span>{nx} <a href=\"{raw}\" download>⬇</a></header>\
         <div class=stage>{el}</div>\
         <script>addEventListener('keydown',e=>{{if(['INPUT','VIDEO','AUDIO'].includes(e.target.tagName)||e.altKey||e.ctrlKey||e.metaKey)return;\
         const k={{ArrowLeft:'prev',ArrowRight:'next',Escape:'up'}}[e.key];const a=k&&document.getElementById(k);if(a)location=a.href}})</script>",
        p = nav("◀ prev", "prev", &prev),
        nx = nav("next ▶", "next", &next),
        n = esc(name),
    );
    page(name, &b)
}

async fn handle(State(app): State<Arc<App>>, req: Request) -> Response {
    let Some(segs) = segments(req.uri().path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut requested = app.root.clone();
    requested.extend(&segs);
    let Some(path) = app.resolve(&requested) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Ok(metadata) = path.metadata() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if metadata.is_dir() {
        return match app.list_dir(&path) {
            Ok(e) => render_dir(&segs, &e).into_response(),
            Err(_) => StatusCode::FORBIDDEN.into_response(),
        };
    }
    if !metadata.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if req.uri().query() == Some("thumb") && matches!(*req.method(), Method::GET | Method::HEAD) {
        let kind = kind_of(&requested);
        if !matches!(kind, Kind::Image | Kind::Video) {
            return StatusCode::NOT_FOUND.into_response();
        }
        if let Some(jpeg) = app
            .thumbnails
            .get(&path, &metadata, kind == Kind::Video)
            .await
        {
            return (
                [
                    (header::CONTENT_TYPE, "image/jpeg"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                jpeg,
            )
                .into_response();
        }
        if kind == Kind::Video {
            return (
                [
                    (header::CONTENT_TYPE, "image/svg+xml"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="white" d="M9 7l8 5-8 5z"/></svg>"#,
            )
                .into_response();
        }
    }
    let wants_view = req
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|p| p == "view"));
    if wants_view {
        let Some(parent) = requested.parent().and_then(|parent| app.resolve(parent)) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return match app.list_dir(&parent) {
            Ok(e) => render_viewer(&segs, &e).into_response(),
            Err(_) => StatusCode::FORBIDDEN.into_response(),
        };
    }
    // ServeFile handles Range requests (video seeking), content-type and caching headers.
    let mime = mime_guess::from_path(requested).first_or_octet_stream();
    match ServeFile::new_with_mime(path, &mime).oneshot(req).await {
        Ok(r) => r.into_response(),
        Err(e) => match e {},
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let dir = args.dir.as_deref().unwrap_or(Path::new("."));
    let root = std::fs::canonicalize(dir).unwrap_or_else(|e| {
        eprintln!("{}: {e}", dir.display());
        std::process::exit(1)
    });
    if !root.is_dir() {
        eprintln!("{}: not a directory", root.display());
        std::process::exit(1)
    }
    let addr = format!("{}:{}", args.bind, args.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| {
            eprintln!("bind {addr}: {e}");
            std::process::exit(1)
        });
    let addr = listener.local_addr().unwrap();
    if !addr.ip().is_loopback() {
        let scope = if addr.ip().is_unspecified() {
            "all interfaces"
        } else {
            "a non-loopback interface"
        };
        eprintln!(
            "warning: listening on {scope} at {addr} without authentication. \
             Anyone who can connect can read shared files. Use --bind 127.0.0.1 for local-only access."
        );
    }
    if args.dir.is_none() {
        eprintln!(
            "warning: no directory specified; sharing the current directory ({})",
            root.display()
        );
    }
    println!("serving {} on http://{addr}", root.display());
    let app = Router::new().fallback(handle).with_state(Arc::new(App {
        root,
        include_hidden: args.include_hidden,
        thumbnails: Thumbnails::default(),
    }));
    axum::serve(listener, app).await.unwrap();
}

#[cfg(all(test, unix))]
mod tests;
