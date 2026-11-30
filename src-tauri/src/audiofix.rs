use crate::settings::AppSettings;
use crate::{amd, gamebar, obs, windows_util};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::HashMap;
use std::fs::FileTimes;
use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
const VIDEO_EXT: &[&str] = &["mp4", "mkv", "mov"];
const QUIET_FOR: Duration = Duration::from_secs(4);
const GIVE_UP_AFTER: Duration = Duration::from_secs(30 * 60);
const RECHECK_FOLDERS: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioFixStatus {
    pub ffmpeg: Option<String>,
    pub fixed: u32,
    pub scanning: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub checked: u32,
    pub fixed: u32,
    pub failed: u32,
}

#[derive(Debug, Clone)]
pub struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

pub fn find_tools() -> Option<Tools> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(
        [
            env("LOCALAPPDATA").map(|p| p.join(r"Microsoft\WinGet\Links")),
            env("ProgramFiles").map(|p| p.join(r"ffmpeg\bin")),
            Some(PathBuf::from(r"C:\ffmpeg\bin")),
            env("ChocolateyInstall").map(|p| p.join("bin")),
            env("USERPROFILE").map(|p| p.join(r"scoop\shims")),
        ]
        .into_iter()
        .flatten(),
    );
    dirs.into_iter().find_map(|d| {
        let (ffmpeg, ffprobe) = (d.join("ffmpeg.exe"), d.join("ffprobe.exe"));
        (ffmpeg.is_file() && ffprobe.is_file()).then_some(Tools { ffmpeg, ffprobe })
    })
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
}

fn probe(tools: &Tools, path: &Path, entries: &str, audio_only: bool) -> Option<String> {
    let mut cmd = Command::new(&tools.ffprobe);
    cmd.args(["-v", "error"]);
    if audio_only {
        cmd.args(["-select_streams", "a:0"]);
    }
    let out = quiet(cmd.args(["-show_entries", entries, "-of", "csv=p=0"]).arg(path))
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn channels(tools: &Tools, path: &Path) -> Option<u32> {
    probe(tools, path, "stream=channels", true)?.parse().ok()
}

fn duration(tools: &Tools, path: &Path) -> Option<f64> {
    probe(tools, path, "format=duration", false)?.parse().ok()
}

fn is_candidate(path: &Path) -> bool {
    let video = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXT.iter().any(|v| v.eq_ignore_ascii_case(e)));
    let hidden = path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s.starts_with('.') || s.eq_ignore_ascii_case("replay_cache") || s.eq_ignore_ascii_case("thumb_cache")
    });
    video && !hidden
}

fn unlocked(path: &Path) -> bool {
    std::fs::OpenOptions::new().read(true).share_mode(0).open(path).is_ok()
}

pub fn convert(tools: &Tools, path: &Path) -> Result<bool, String> {
    match channels(tools, path) {
        Some(n) if n > 6 => {}
        _ => return Ok(false),
    }
    let dir = path.parent().ok_or("No folder")?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let tmp = dir.join(format!(".{stem}.stereo.{ext}"));
    let meta = path.metadata().map_err(|e| e.to_string())?;
    let (created, modified) = (meta.created().ok(), meta.modified().ok());
    let before = duration(tools, path).unwrap_or(0.0);

    let mut cmd = Command::new(&tools.ffmpeg);
    cmd.args(["-v", "error", "-y", "-i"])
        .arg(path)
        .args(["-map", "0:v", "-map", "0:a", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k", "-ac", "2", "-map_metadata", "0"]);
    if ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov") {
        cmd.args(["-movflags", "+faststart"]);
    }
    let ok = quiet(cmd.arg(&tmp)).status().map(|s| s.success()).unwrap_or(false);
    let good = ok && channels(tools, &tmp) == Some(2) && (duration(tools, &tmp).unwrap_or(-1.0) - before).abs() < 0.5;
    if !good {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("FFmpeg couldn't convert {}", path.display()));
    }
    if let Err(e) = windows_util::move_to_recycle_bin(&[path.to_path_buf()]) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    let mut times = FileTimes::new();
    if let Some(m) = modified {
        times = times.set_modified(m);
    }
    if let Some(c) = created {
        times = times.set_created(c);
    }
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = f.set_times(times);
    }
    Ok(true)
}

pub enum Report {
    Fixed(PathBuf),
    Scanned(ScanResult),
}

pub struct AudioFixer {
    settings: Arc<RwLock<AppSettings>>,
    report: Box<dyn Fn(Report) + Send + Sync>,
    tx: mpsc::Sender<PathBuf>,
    watchers: Mutex<(Vec<PathBuf>, Vec<RecommendedWatcher>)>,
    fixed: AtomicU32,
    scanning: AtomicBool,
}

impl AudioFixer {
    pub fn start(settings: Arc<RwLock<AppSettings>>, report: impl Fn(Report) + Send + Sync + 'static) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let fixer = Arc::new(Self {
            settings,
            report: Box::new(report),
            tx,
            watchers: Mutex::new((Vec::new(), Vec::new())),
            fixed: AtomicU32::new(0),
            scanning: AtomicBool::new(false),
        });
        let worker = Arc::clone(&fixer);
        thread::Builder::new()
            .name("audio-fix".into())
            .spawn(move || worker.run(rx))
            .ok();
        fixer.rewatch();
        fixer
    }

    pub fn status(&self) -> AudioFixStatus {
        AudioFixStatus {
            ffmpeg: find_tools().map(|t| t.ffmpeg.to_string_lossy().into_owned()),
            fixed: self.fixed.load(Ordering::Relaxed),
            scanning: self.scanning.load(Ordering::Relaxed),
        }
    }

    fn targets(&self) -> Vec<PathBuf> {
        let main = {
            let s = self.settings.read();
            if !s.fix_surround_audio {
                return Vec::new();
            }
            s.clips_directory.clone()
        };
        let mut found = vec![main];
        if let Some(st) = amd::status().settings {
            found.push(PathBuf::from(st.output_folder));
        }
        if let Some(g) = gamebar::status() {
            found.push(PathBuf::from(g.settings.output_folder));
        }
        if obs::running() {
            if let Some(st) = obs::status().settings {
                found.push(PathBuf::from(st.record_folder));
            }
        }
        let key = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
        found.retain(|p| !p.as_os_str().is_empty() && p.is_dir());
        found.sort_by_key(|p| key(p));
        found.dedup_by_key(|p| key(p));
        let all = found.clone();
        found.retain(|p| {
            let k = key(p);
            !all.iter().any(|o| {
                let ok = key(o);
                ok != k && k.starts_with(&format!("{ok}\\"))
            })
        });
        found
    }

    pub fn rewatch(&self) {
        let targets = self.targets();
        let mut guard = self.watchers.lock();
        if guard.0 == targets {
            return;
        }
        let mut watchers = Vec::new();
        for root in &targets {
            let tx = self.tx.clone();
            let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                let wanted = matches!(
                    ev.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_)) | EventKind::Modify(ModifyKind::Data(_))
                );
                if !wanted {
                    return;
                }
                for p in ev.paths {
                    if is_candidate(&p) {
                        let _ = tx.send(p);
                    }
                }
            });
            if let Ok(mut w) = watcher {
                if w.watch(root, RecursiveMode::Recursive).is_ok() {
                    watchers.push(w);
                }
            }
        }
        *guard = (targets, watchers);
    }

    fn run(&self, rx: mpsc::Receiver<PathBuf>) {
        let mut pending: HashMap<PathBuf, (Instant, Instant)> = HashMap::new();
        let mut last_check = Instant::now();
        loop {
            if last_check.elapsed() >= RECHECK_FOLDERS {
                last_check = Instant::now();
                self.rewatch();
            }
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(p) => {
                    let now = Instant::now();
                    pending.entry(p).and_modify(|e| e.1 = now).or_insert((now, now));
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if pending.is_empty() {
                continue;
            }
            let due: Vec<PathBuf> = pending
                .iter()
                .filter(|(_, (_, last))| last.elapsed() >= QUIET_FOR)
                .map(|(p, _)| p.clone())
                .collect();
            for p in due {
                let first_seen = pending.get(&p).map(|e| e.0).unwrap_or_else(Instant::now);
                if !p.is_file() {
                    pending.remove(&p);
                    continue;
                }
                if !unlocked(&p) {
                    if first_seen.elapsed() > GIVE_UP_AFTER {
                        pending.remove(&p);
                    }
                    continue;
                }
                pending.remove(&p);
                if !self.settings.read().fix_surround_audio {
                    continue;
                }
                let Some(tools) = find_tools() else { continue };
                if let Ok(true) = convert(&tools, &p) {
                    self.fixed.fetch_add(1, Ordering::Relaxed);
                    (self.report)(Report::Fixed(p));
                }
            }
        }
    }

    pub fn scan_existing(self: &Arc<Self>) -> Result<(), String> {
        let tools = find_tools().ok_or("FFmpeg wasn't found on this PC.")?;
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let roots: Vec<PathBuf> = {
            let s = self.settings.read();
            std::iter::once(s.clips_directory.clone())
                .chain(s.extra_clip_directories.iter().cloned())
                .collect()
        };
        let me = Arc::clone(self);
        thread::spawn(move || {
            let mut result = ScanResult { checked: 0, fixed: 0, failed: 0 };
            for root in roots.iter().filter(|r| r.is_dir()) {
                let files = WalkDir::new(root)
                    .max_depth(6)
                    .into_iter()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().is_file() && is_candidate(e.path()) && unlocked(e.path()));
                for entry in files {
                    result.checked += 1;
                    match convert(&tools, entry.path()) {
                        Ok(true) => result.fixed += 1,
                        Ok(false) => {}
                        Err(_) => result.failed += 1,
                    }
                }
            }
            me.fixed.fetch_add(result.fixed, Ordering::Relaxed);
            me.scanning.store(false, Ordering::SeqCst);
            (me.report)(Report::Scanned(result));
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn audiofix_live() {
        let file = PathBuf::from(std::env::var("OVERCLIP_TEST_CLIP").expect("OVERCLIP_TEST_CLIP"));
        let tools = find_tools();
        println!("tools: {tools:?}");
        println!("candidate: {} unlocked: {}", is_candidate(&file), unlocked(&file));
        let tools = tools.expect("ffmpeg");
        println!("channels before: {:?} duration {:?}", channels(&tools, &file), duration(&tools, &file));
        println!("convert: {:?}", convert(&tools, &file));
        println!("channels after: {:?}", channels(&tools, &file));
    }

    #[test]
    #[ignore]
    fn audiofix_watch_live() {
        let src = PathBuf::from(std::env::var("OVERCLIP_TEST_CLIP").expect("OVERCLIP_TEST_CLIP"));
        let root = std::env::temp_dir().join("overclip-audiofix-watch");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings = AppSettings {
            clips_directory: root.clone(),
            ..AppSettings::default()
        };
        let (tx, rx) = mpsc::channel();
        let fixer = AudioFixer::start(Arc::new(RwLock::new(settings)), move |r| {
            if let Report::Fixed(p) = r {
                let _ = tx.send(p);
            }
        });
        println!("watching: {:?}", fixer.watchers.lock().0);
        thread::sleep(Duration::from_secs(1));
        let game = root.join("Some Game");
        std::fs::create_dir_all(&game).unwrap();
        let dst = game.join("Clip_replay.mp4");
        std::fs::copy(&src, &dst).unwrap();
        let t0 = Instant::now();
        let fixed = rx.recv_timeout(Duration::from_secs(40));
        println!("report after {:.1}s: {fixed:?}", t0.elapsed().as_secs_f64());
        let tools = find_tools().unwrap();
        println!("channels now: {:?}", channels(&tools, &dst));
        let _ = std::fs::remove_dir_all(&root);
    }
}
