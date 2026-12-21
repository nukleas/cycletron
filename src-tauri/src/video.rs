//! Render Video, from the app. Runs this binary's `render` command
//! (`render.rs`) on a show file with `--progress json` and forwards its events
//! to the main window as `render-video`. Its own events pass through as they
//! come: exporting, plan, frames, notice. Then exactly one ending: `done`,
//! `error` or `cancelled`. One render at a time. Cancel sends SIGTERM, and the
//! render answers by stopping its encoders and removing its parts.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager as _, State};

/// stderr lines kept, for a render that dies without saying why.
const STDERR_TAIL: usize = 12;

#[derive(Default)]
pub struct VideoState {
    running: Mutex<Option<Running>>,
}

struct Running {
    pid: u32,
    out: PathBuf,
    cancelled: Arc<AtomicBool>,
}

impl VideoState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop the running render, if any. The ending event follows when it exits.
    pub fn cancel(&self) {
        let running = self.running.lock();
        let Some(r) = running.as_ref() else { return };
        r.cancelled.store(true, Ordering::SeqCst);
        terminate(r.pid, &r.out);
    }
}

#[cfg(unix)]
fn terminate(pid: u32, _out: &Path) {
    // SAFETY: kill(2) on a child of this process that is not yet reaped: the
    // caller holds the `running` lock, which is cleared before the child is waited on.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

/// No signals to catch on Windows: end the tree, then remove its parts as the render would.
#[cfg(not(unix))]
fn terminate(pid: u32, out: &Path) {
    let _ = crate::ffmpeg::command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Some(dir) = out.parent() {
        let _ = std::fs::remove_dir_all(dir.join(format!(".render-{pid}")));
    }
}

/// Start rendering `show` to `out`, at `quality` and `size` ("WIDTHxHEIGHT")
/// when given, else the show's. Progress arrives as `render-video` events.
#[tauri::command]
pub fn render_video(
    app: AppHandle,
    show: String,
    out: String,
    quality: Option<String>,
    size: Option<String>,
    app_state: State<'_, crate::state::AppState>,
    state: State<'_, VideoState>,
) -> Result<(), String> {
    if !show.to_ascii_lowercase().ends_with(".show.toml") {
        return Err(format!("{show}: not a show file (*.show.toml)"));
    }
    let show_pb = PathBuf::from(&show);
    let lib_root = app_state.library_root();
    if !crate::library::within(&lib_root, &show_pb) && !app_state.is_read_authorized(&show_pb) {
        return Err(format!(
            "{}: open the show file first before rendering",
            show_pb.display()
        ));
    }
    let out_pb = PathBuf::from(&out);
    if !out_pb
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
    {
        return Err("Rendered video output path must end in .mp4.".into());
    }
    if !crate::library::within(&lib_root, &out_pb) && !app_state.is_write_authorized(&out_pb) {
        return Err("Choose the output video location in the Save dialog first.".into());
    }
    app_state.authorize_read(&out_pb);

    let mut running = state.running.lock();
    if running.is_some() {
        return Err("a video is already rendering".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut args = vec![
        "render".to_string(),
        show,
        "--out".into(),
        out.clone(),
        "--progress".into(),
        "json".into(),
        "--require-trusted-viz".into(),
    ];
    if let Some(q) = quality {
        args.extend(["--quality".into(), q]);
    }
    if let Some(s) = size {
        args.extend(["--size".into(), s]);
    }
    let mut child = crate::ffmpeg::command(exe)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start the render: {e}"))?;
    let cancelled = Arc::new(AtomicBool::new(false));
    *running = Some(Running {
        pid: child.id(),
        out: out_pb.clone(),
        cancelled: cancelled.clone(),
    });
    drop(running);

    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let (tail_tx, tail_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tail_tx.send(drain_stderr(stderr));
    });
    std::thread::spawn(move || {
        // The render's own ending, held back until the process is gone.
        let mut ending: Option<Value> = None;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match event["event"].as_str() {
                Some("done" | "error") => ending = Some(event),
                _ => {
                    let _ = app.emit_to("main", "render-video", event);
                }
            }
        }
        // Cleared before the child is reaped, so Cancel never signals a reused pid.
        app.state::<VideoState>().running.lock().take();
        let status = child.wait();
        let stderr = tail_rx.recv().unwrap_or_default();
        let ending = if cancelled.load(Ordering::SeqCst) {
            json!({"event": "cancelled"})
        } else {
            match (ending, status) {
                (Some(e), Ok(s)) if e["event"] == "done" && s.success() => {
                    app.state::<crate::state::AppState>()
                        .authorize_read(&out_pb);
                    e
                }
                (Some(e), _) if e["event"] == "error" => enrich_error_event(e, &stderr),
                (_, Ok(s)) => {
                    json!({"event": "error", "message": failure(&format!("the render exited {s}"), &stderr)})
                }
                (_, Err(e)) => {
                    json!({"event": "error", "message": failure(&e.to_string(), &stderr)})
                }
            }
        };
        let _ = app.emit_to("main", "render-video", ending);
    });
    Ok(())
}

/// Drain `stderr` to EOF line-by-line via raw byte reads + lossy UTF-8 decoding
/// so non-UTF-8 bytes from `ffmpeg` never stop pipe draining.
fn drain_stderr<R: std::io::Read>(stderr: R) -> String {
    let mut reader = BufReader::new(stderr);
    let mut tail = std::collections::VecDeque::with_capacity(STDERR_TAIL);
    let mut raw_buf = Vec::new();
    loop {
        raw_buf.clear();
        match reader.read_until(b'\n', &mut raw_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while matches!(raw_buf.last(), Some(b'\n' | b'\r')) {
                    raw_buf.pop();
                }
                let line = String::from_utf8_lossy(&raw_buf).into_owned();
                if tail.len() == STDERR_TAIL {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        }
    }
    Vec::from(tail).join("\n")
}

fn enrich_error_event(mut event: Value, stderr: &str) -> Value {
    let err_lines: Vec<&str> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if err_lines.is_empty() {
        return event;
    }
    let tail_text = err_lines.join("\n");
    if let Some(msg) = event.get("message").and_then(Value::as_str)
        && !msg.contains(&tail_text)
    {
        event["message"] = Value::String(format!("{msg}\n{tail_text}"));
    }
    event
}

fn failure(what: &str, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        what.to_string()
    } else {
        format!("{what}:\n{stderr}")
    }
}

/// Stop the running render; a `cancelled` event follows.
#[tauri::command]
pub fn cancel_render_video(state: State<'_, VideoState>) {
    state.cancel();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_stderr_continues_past_non_utf8_bytes_and_keeps_tail() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"first line\n");
        raw.extend_from_slice(&[0xff, 0xfe, b' ', b'b', b'a', b'd', b'\r', b'\n']);
        for i in 0..15 {
            raw.extend_from_slice(format!("ffmpeg error line {i}\n").as_bytes());
        }
        let drained = drain_stderr(&raw[..]);
        let lines: Vec<&str> = drained.lines().collect();
        assert_eq!(lines.len(), STDERR_TAIL);
        assert_eq!(lines.last().copied(), Some("ffmpeg error line 14"));
    }

    #[test]
    fn enrich_error_event_appends_ffmpeg_stderr_when_missing() {
        let ev = json!({"event": "error", "message": "ffmpeg writer closed"});
        let out = enrich_error_event(ev, "\n[libx264] height not divisible by 2\n");
        assert_eq!(
            out["message"].as_str(),
            Some("ffmpeg writer closed\n[libx264] height not divisible by 2")
        );

        // Already present: no duplicate append.
        let dup = enrich_error_event(out.clone(), "[libx264] height not divisible by 2");
        assert_eq!(dup, out);
    }
}
