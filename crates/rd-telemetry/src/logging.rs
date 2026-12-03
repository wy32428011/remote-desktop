use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use tracing_subscriber::EnvFilter;

static LOG_INIT: Once = Once::new();

#[derive(Clone)]
struct RollingFileWriter {
    inner: Arc<Mutex<RollingState>>,
}

struct RollingState {
    dir: PathBuf,
    max_bytes: u64,
    max_files: usize,
    written: u64,
    file: File,
}

impl RollingState {
    fn open_current(dir: &Path) -> io::Result<(File, u64)> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("remote_desktop.log");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok((file, len))
    }

    fn rotate_if_needed(&mut self) -> io::Result<()> {
        if self.written < self.max_bytes {
            return Ok(());
        }
        let _ = self.file.flush();
        for idx in (1..self.max_files).rev() {
            let src = self.dir.join(format!("remote_desktop.{idx}.log"));
            let dst = self.dir.join(format!("remote_desktop.{}.log", idx + 1));
            if src.exists() {
                let _ = std::fs::rename(&src, &dst);
            }
        }
        let base = self.dir.join("remote_desktop.log");
        if base.exists() && self.max_files > 0 {
            let _ = std::fs::rename(&base, self.dir.join("remote_desktop.1.log"));
        }
        let (file, len) = Self::open_current(&self.dir)?;
        self.file = file;
        self.written = len;
        Ok(())
    }
}

struct GuardWriter(Arc<Mutex<RollingState>>);

impl Write for GuardWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.0.lock().expect("log lock poisoned");
        let _ = st.rotate_if_needed();
        let n = st.file.write(buf)?;
        st.written = st.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut st = self.0.lock().expect("log lock poisoned");
        st.file.flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RollingFileWriter {
    type Writer = GuardWriter;

    fn make_writer(&'a self) -> Self::Writer {
        GuardWriter(self.inner.clone())
    }
}

pub fn init_logging(log_dir: &Path, level: &str, max_file_size_mb: u64, max_files: usize) {
    let dir = log_dir.to_path_buf();
    let lvl = level.to_string();
    LOG_INIT.call_once(move || {
        let env_raw = std::env::var("RUST_LOG").ok().filter(|s| !s.trim().is_empty());
        let filter = env_raw
            .and_then(|s| EnvFilter::try_new(s).ok())
            .unwrap_or_else(|| {
                EnvFilter::new(format!("{lvl},iroh=warn,swarm_discovery=warn,mdns_sd=warn"))
            });

        if let Ok((file, len)) = RollingState::open_current(&dir) {
            let writer = RollingFileWriter {
                inner: Arc::new(Mutex::new(RollingState {
                    dir,
                    max_bytes: max_file_size_mb.max(1) * 1024 * 1024,
                    max_files: max_files.max(1),
                    written: len,
                    file,
                })),
            };
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .try_init();
        } else {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    });
}
