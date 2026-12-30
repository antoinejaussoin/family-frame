use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tokio::process::{Child, Command};
use tracing::info;

/// Chromium has to load `/dashboard` and paint 1600×1200. Keep this above the
/// 35s per-source timeout so a slow Meross poll cannot strand the raster.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(45);

pub fn detect_chrome(configured: &str) -> Option<PathBuf> {
    if !configured.trim().is_empty() {
        let p = PathBuf::from(configured.trim());
        if p.exists() {
            return Some(p);
        }
    }
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
    ] {
        if let Ok(out) = std::process::Command::new("which").arg(name).output() {
            if out.status.success() {
                let line = String::from_utf8_lossy(&out.stdout);
                let path = line.trim();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
            }
        }
    }
    // macOS installs Chrome as an .app; it is not on PATH.
    for path in [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
        "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ] {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub async fn capture_dashboard(chrome: &std::path::Path, url: &str) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir().context("temp dir for screenshot")?;
    let png_path = dir.path().join("dashboard.png");
    let user_data = dir.path().join("chrome-profile");
    std::fs::create_dir_all(&user_data)?;

    info!(%url, chrome = %chrome.display(), "capturing dashboard");
    // --single-process / --no-zygote SIGSEGV current Chrome on macOS.
    let mut cmd = Command::new(chrome);
    cmd.arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--disable-dev-shm-usage")
        .arg("--no-first-run")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-extensions")
        .arg("--hide-scrollbars")
        .arg("--disable-lcd-text")
        .arg("--disable-font-subpixel-positioning")
        .arg("--font-render-hinting=full")
        .arg("--force-device-scale-factor=1")
        .arg("--default-background-color=FFFFFFFF")
        .arg("--window-size=1600,1200")
        .arg("--virtual-time-budget=8000")
        .arg(format!("--user-data-dir={}", user_data.display()))
        .arg(format!("--screenshot={}", png_path.display()))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", chrome.display()))?;
    let mut session = ChromeSession::new(child);

    let mut stderr = session.child.stderr.take().expect("piped stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut buf).await;
        buf
    });

    let deadline = Instant::now() + SCREENSHOT_TIMEOUT;
    loop {
        if png_ready(&png_path) {
            session.kill_and_reap().await;
            return Ok(std::fs::read(&png_path)?);
        }
        if let Some(status) = session.child.try_wait()? {
            session.kill_tree();
            session.disarm();
            if png_path.exists() {
                return Ok(std::fs::read(&png_path)?);
            }
            bail!(
                "chrome exited with {status} and wrote no screenshot{}",
                chrome_stderr_suffix(stderr_task.await.unwrap_or_default())
            );
        }
        if Instant::now() > deadline {
            session.kill_and_reap().await;
            if png_path.exists() {
                return Ok(std::fs::read(&png_path)?);
            }
            bail!(
                "chrome timed out writing {}{}",
                png_path.display(),
                chrome_stderr_suffix(stderr_task.await.unwrap_or_default())
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn png_ready(png_path: &std::path::Path) -> bool {
    png_path
        .exists()
        .then(|| std::fs::metadata(png_path).ok())
        .flatten()
        .is_some_and(|meta| meta.len() > 8_000)
}

struct ChromeSession {
    child: Child,
    root: Option<u32>,
}

impl ChromeSession {
    fn new(child: Child) -> Self {
        let root = child.id();
        Self { child, root }
    }

    fn disarm(&mut self) {
        self.root = None;
    }

    fn kill_tree(&self) {
        if let Some(root) = self.root {
            kill_process_tree(root);
        }
    }

    async fn kill_and_reap(&mut self) {
        self.kill_tree();
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        self.disarm();
    }
}

impl Drop for ChromeSession {
    fn drop(&mut self) {
        self.kill_tree();
        let _ = self.child.start_kill();
    }
}

/// Chromium forks zygote / renderer / crashpad children, and some of those
/// leave the parent process group. Kill the whole descendant tree so a
/// timed-out screenshot cannot leak PIDs until the container cannot fork.
fn kill_process_tree(root: u32) {
    let mut pids = descendant_pids(root);
    pids.push(root);
    pids.sort_unstable();
    pids.dedup();
    for pid in pids.into_iter().rev() {
        signal_kill(pid);
    }
    #[cfg(unix)]
    unsafe {
        libc::killpg(root as i32, libc::SIGKILL);
    }
}

fn descendant_pids(root: u32) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    seen.insert(root);
    while let Some(pid) = stack.pop() {
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if seen.insert(kid) {
                    found.push(kid);
                    stack.push(kid);
                }
            }
        }
    }
    found
}

fn signal_kill(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

fn chrome_stderr_suffix(bytes: Vec<u8>) -> String {
    let log = String::from_utf8_lossy(&bytes);
    let t = log.trim();
    if t.is_empty() {
        return String::new();
    }
    let t = if t.len() > 400 {
        &t[t.len() - 400..]
    } else {
        t
    };
    format!("; chrome stderr: {t}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn kill_process_tree_stops_forked_children() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & sleep 30 & wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep tree");
        let root = child.id();
        std::thread::sleep(Duration::from_millis(150));
        let before = descendant_pids(root);
        assert!(before.len() >= 2, "expected sleep children, got {before:?}");
        kill_process_tree(root);
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(150));
        let leftover: Vec<u32> = before
            .into_iter()
            .filter(|pid| pid_is_alive(*pid))
            .collect();
        assert!(leftover.is_empty(), "children still alive: {leftover:?}");
        assert!(!pid_is_alive(root));
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[test]
    fn screenshot_timeout_exceeds_source_timeout() {
        assert!(SCREENSHOT_TIMEOUT > Duration::from_secs(35));
    }
}
