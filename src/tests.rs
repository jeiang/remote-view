use std::{fs, os::unix::fs::symlink};

use axum::body::{to_bytes, Body};

use super::*;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn requests_are_limited_to_the_share() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "remote-view-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    fs::create_dir(&fixture.0).unwrap();
    let root = fixture.0.join("share");
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();

    fs::create_dir(root.join(".hidden")).unwrap();
    fs::write(root.join(".hidden").join("file.png"), "hidden fixture").unwrap();
    fs::write(root.join("public.txt"), "shared fixture").unwrap();
    let outside = fixture.0.join("outside.txt");
    fs::write(&outside, "outside fixture").unwrap();
    symlink(&outside, root.join("outside-link.txt")).unwrap();
    symlink(".hidden", root.join("hidden-link")).unwrap();
    symlink("public.txt", root.join("public-link.txt")).unwrap();

    let get = |include_hidden, uri: &'static str| {
        Router::new()
            .fallback(handle)
            .with_state(Arc::new(App {
                root: root.clone(),
                include_hidden,
                thumbnails: Thumbnails::default(),
            }))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
    };

    let listing = get(false, "/").await.unwrap();
    assert_eq!(listing.status(), StatusCode::OK);
    let body = to_bytes(listing.into_body(), 4096).await.unwrap();
    let listing = std::str::from_utf8(&body).unwrap();
    assert!(listing.contains("public-link.txt"));
    for name in [".hidden", "hidden-link", "outside-link.txt"] {
        assert!(!listing.contains(name), "unexpected entry: {name}");
    }

    for uri in [
        "/.hidden/file.png",
        "/.hidden/file.png?view",
        "/hidden-link/file.png?thumb",
        "/outside-link.txt",
    ] {
        assert_eq!(
            get(false, uri).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        get(false, "/public-link.txt").await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        get(true, "/.hidden/file.png").await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        get(true, "/outside-link.txt").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}
