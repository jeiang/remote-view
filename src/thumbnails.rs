use std::{
    collections::VecDeque,
    fs::{File, Metadata},
    io::Seek,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use axum::body::Bytes;
use tokio::{
    process::Command,
    sync::{OnceCell, Semaphore},
    time::timeout,
};

const CACHE_SIZE: usize = 256;
const MAX_JPEG_SIZE: usize = 256 * 1024;
const SCALE: &str =
    "scale=320:240:force_original_aspect_ratio=decrease:out_range=full,setsar=1,format=yuvj420p";

#[derive(PartialEq)]
struct Version {
    modified: SystemTime,
    len: u64,
    video: bool,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

struct Cached {
    path: PathBuf,
    version: Version,
    preview: Arc<OnceCell<Option<Bytes>>>,
}

pub(crate) struct Thumbnails {
    cache: Mutex<VecDeque<Cached>>,
    encoders: Semaphore,
}

impl Default for Thumbnails {
    fn default() -> Self {
        Self {
            cache: Mutex::default(),
            encoders: Semaphore::new(2),
        }
    }
}

impl Thumbnails {
    pub(crate) async fn get(&self, path: &Path, metadata: &Metadata, video: bool) -> Option<Bytes> {
        let version = Version {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
            video,
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        };
        self.entry(path, version)
            .get_or_init(|| async {
                let _slot = self.encoders.acquire().await.ok()?;
                let file = tokio::fs::File::open(path).await.ok()?.into_std().await;
                render(&file, video).await
            })
            .await
            .clone()
    }

    fn entry(&self, path: &Path, version: Version) -> Arc<OnceCell<Option<Bytes>>> {
        let mut cache = self.cache.lock().unwrap();
        if let Some(index) = cache
            .iter()
            .position(|entry| entry.path == path && entry.version.video == version.video)
        {
            let entry = cache.remove(index).unwrap();
            if entry.version == version {
                let preview = entry.preview.clone();
                cache.push_back(entry);
                return preview;
            }
        }
        if cache.len() == CACHE_SIZE {
            cache.pop_front();
        }
        let preview = Arc::new(OnceCell::new());
        cache.push_back(Cached {
            path: path.to_owned(),
            version,
            preview: preview.clone(),
        });
        preview
    }
}

async fn render(mut file: &File, video: bool) -> Option<Bytes> {
    if video {
        // Sample every quarter second and accept luma between 40 and 215 on a 0–255 scale.
        let filter = format!(
            "select='isnan(prev_selected_t)+gte(t-prev_selected_t,0.25)',{SCALE},signalstats,\
             metadata=mode=select:key=lavfi.signalstats.YAVG:value=40:function=greater,\
             metadata=mode=select:key=lavfi.signalstats.YAVG:value=215:function=less"
        );
        let preview = frame(file, &filter, &["-t", "5"]).await?;
        if !preview.is_empty() {
            return Some(preview);
        }
        file.rewind().ok()?;
    }
    let preview = frame(file, SCALE, &[]).await?;
    (!preview.is_empty()).then_some(preview)
}

async fn frame(file: &File, filter: &str, input_args: &[&str]) -> Option<Bytes> {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-max_alloc",
            "134217728",
            "-threads",
            "1",
            "-max_pixels",
            "67108864",
        ])
        // Pass only the open source file; demuxers must not read other paths or URLs.
        .args(["-protocol_whitelist", "fd"])
        .args(input_args)
        .args([
            "-i",
            "fd:",
            "-map",
            "0:V:0",
            "-filter_threads",
            "1",
            "-vf",
            filter,
        ])
        .args([
            "-frames:v",
            "1",
            "-c:v",
            "mjpeg",
            "-threads",
            "1",
            "-pix_fmt",
            "yuvj420p",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .stdin(Stdio::from(file.try_clone().ok()?))
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(6), ffmpeg.output())
        .await
        .ok()?
        .ok()?;
    (output.status.success() && output.stdout.len() <= MAX_JPEG_SIZE)
        .then(|| Bytes::from(output.stdout))
}
