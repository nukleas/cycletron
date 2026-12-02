mod agent_loop;
mod cli;
mod codex_oauth;
mod commands;
mod demos;
mod desktop_theme;
mod export;
mod ffmpeg;
mod files;
mod fs_util;
mod library;
mod library_index;
mod link;
mod logs;
mod menu;
mod midi_input;
#[cfg(target_os = "linux")]
mod mpris;
mod oauth;
mod oauth_store;
mod osc;
mod pack_import;
mod packs;
mod persistence;
mod playback;
mod recording;
mod render;
mod sample_sets;
mod secrets;
mod settings;
mod shortcuts;
mod snapshots;
mod sounds;
mod state;
mod telemetry;
mod tray;
mod video;
mod xai_oauth;

use state::AppState;
use tauri::Manager;
use tauri::{WebviewUrl, WebviewWindowBuilder};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

// Production-only: embed `ui/dist` and serve it over localhost with COOP/COEP
// so WebKit grants SharedArrayBuffer. Dev builds talk to Vite instead, so we
// do not require `ui/dist` (or npm install) just to compile `cargo tauri dev`.
#[cfg(not(debug_assertions))]
pub(crate) mod production_frontend {
    use http_body_util::Full;
    use hyper::body::Bytes;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use rust_embed::Embed;
    use tauri::async_runtime;
    use tokio::net::TcpListener;

    /// Embeds the production frontend (`ui/dist`) at compile time.
    /// Built by `beforeBuildCommand` (`npm run build`) before release compiles.
    #[derive(Embed)]
    #[folder = "$CARGO_MANIFEST_DIR/../ui/dist"]
    struct FrontendAssets;

    /// Minimal HTTP server on a random localhost port that always sets the
    /// headers required for SharedArrayBuffer.
    pub async fn start_local_frontend_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind local frontend server");
        let port = listener.local_addr().unwrap().port();

        async_runtime::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!("frontend server accept error: {e}");
                        continue;
                    }
                };

                let io = TokioIo::new(stream);

                async_runtime::spawn(async move {
                    let service = service_fn(|req: Request<hyper::body::Incoming>| async move {
                        serve_embedded_asset(req).await
                    });

                    if let Err(err) = http1::Builder::new().serve_connection(io, service).await {
                        tracing::debug!("frontend server connection error: {err}");
                    }
                });
            }
        });

        port
    }

    async fn serve_embedded_asset(
        req: Request<hyper::body::Incoming>,
    ) -> Result<Response<Full<Bytes>>, hyper::Error> {
        let path = req.uri().path().trim_start_matches('/');

        // Default to index.html for SPA-style routing
        let file_path = if path.is_empty() || path == "index.html" {
            "index.html"
        } else {
            path
        };

        let file = FrontendAssets::get(file_path);

        let response = if let Some(content) = file {
            let mime = mime_guess::from_path(file_path).first_or_octet_stream();

            Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", mime.as_ref())
                .header("Cross-Origin-Opener-Policy", "same-origin")
                .header("Cross-Origin-Embedder-Policy", "require-corp")
                .header("Cross-Origin-Resource-Policy", "same-origin")
                .body(Full::from(Bytes::from(content.data.into_owned())))
                .unwrap()
        } else {
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("Cross-Origin-Opener-Policy", "same-origin")
                .header("Cross-Origin-Embedder-Policy", "require-corp")
                .header("Cross-Origin-Resource-Policy", "same-origin")
                .body(Full::from(Bytes::from_static(b"Not Found")))
                .unwrap()
        };

        Ok(response)
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    // A command line use of the binary runs and exits here, before any window.
    let args: Vec<String> = std::env::args().collect();
    if let Some(parsed) = cli::parse(&args) {
        std::process::exit(cli::run(parsed, context).into());
    }

    // Compose two layers: stderr fmt for dev, and a bounded ring buffer
    // so the in-app Logs modal can show recent activity without reaching
    // out to the OS log facility.
    let filter = EnvFilter::from_default_env().add_directive("cycletron=debug".parse().unwrap());
    let fmt_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .with(logs::InMemoryLayer)
        .init();

    // Must run before the updater can move the live bundle aside — see
    // commands::relaunch_app.
    commands::capture_installed_app_path();

    let app_state = AppState::new();

    tauri::Builder::default()
        // Single-instance must be registered before any other plugin so a
        // second launch (e.g. opening a file from Finder) is short-circuited
        // and its argv forwarded to the existing window.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            crate::commands::handle_second_instance(app, args);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .manage(app_state)
        .manage(tray::TrayStateHolder::new())
        .manage(midi_input::MidiInputState::new())
        .manage(recording::RecordingState::new())
        .manage(video::VideoState::new())
        .setup(|app| {
            // Resolve the app data dir (e.g. ~/Library/Application Support/com.nukleas.cycletron)
            // and hand it to AppState so recents + session snapshots can persist.
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("cycletron"));
            if let Err(e) = std::fs::create_dir_all(&data_dir) {
                tracing::warn!("could not create app data dir {}: {e}", data_dir.display());
            }

            let state = app.state::<AppState>();
            if let Err(e) = state.initialize(data_dir) {
                tracing::error!("initialization failed: {e}");
            }

            // Seed the strudel sample-set bank names for the agent's sound
            // catalog (no-op when the set isn't downloaded).
            sample_sets::refresh_bank_names(app.handle());

            // An import cannot span a restart, so anything still staged is the
            // residue of a crash or a force-quit mid-review.
            pack_import::sweep_import_temp(app.handle());

            // Native menu — emits `menu:<action>` events consumed by the frontend.
            let recents = app.state::<AppState>().recents.lock().entries.clone();
            let menu = menu::build_app_menu(app.handle(), &recents)?;
            app.set_menu(menu)?;
            let handle = app.handle().clone();
            app.on_menu_event(move |_window, event| {
                menu::handle_menu_event(&handle, event);
            });

            // System tray — playback transport + show/quit.
            match tray::build_tray(app.handle()) {
                Ok(tray_state) => {
                    let holder = app.state::<tray::TrayStateHolder>();
                    *holder.play_pause.lock() = Some(tray_state.play_pause_item);
                }
                Err(e) => tracing::warn!("tray setup failed: {e}"),
            }

            // Follow the desktop palette when the user asks us to.
            desktop_theme::spawn_watcher(app.handle().clone());

            // MPRIS: media keys and every desktop now-playing surface.
            #[cfg(target_os = "linux")]
            mpris::init(app.handle().clone());

            // SIGTERM/SIGINT skip Tauri's Exit event. Unlink the state file
            // anyway, or a widget keeps reporting a session that is gone.
            #[cfg(unix)]
            {
                tauri::async_runtime::spawn(async {
                    let term =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
                    let int =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
                    let (Ok(mut term), Ok(mut int)) = (term, int) else {
                        return;
                    };
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = int.recv() => {}
                    }
                    crate::playback::remove_runtime_state_file();
                    std::process::exit(0);
                });
            }

            // System-wide shortcuts (Cmd+Shift+Space, etc.).
            if let Err(e) = shortcuts::register_defaults(app.handle()) {
                tracing::warn!("global shortcuts setup failed: {e}");
            }

            // External-change watcher: emits `file-externally-changed`
            // whenever the current session file's mtime changes on disk.
            commands::spawn_external_change_watcher(app.handle().clone());

            // === Proper fix for SharedArrayBuffer in production ===
            // On macOS WKWebView, the `tauri://localhost` scheme does not expose
            // SharedArrayBuffer/Atomics even with COOP/COEP headers.
            //
            // Solution: In release builds we serve the embedded frontend over a
            // real `http://127.0.0.1` origin (with the three required headers
            // injected on every response). This makes WebKit grant full SAB support.
            //
            // In debug builds we keep pointing at the Vite dev server (fast HMR).
            #[cfg(debug_assertions)]
            let main_window = {
                // Dev: use Vite dev server (headers already set in vite.config.ts)
                WebviewWindowBuilder::new(
                    app,
                    "main",
                    WebviewUrl::External(
                        app.config()
                            .build
                            .dev_url
                            .clone()
                            .expect("devUrl must be set for debug builds")
                            .to_string()
                            .parse()
                            .unwrap(),
                    ),
                )
                .title("Cycletron")
                .inner_size(1400.0, 900.0)
                .min_inner_size(900.0, 600.0)
                .resizable(true)
                .build()?
            };
            #[cfg(not(debug_assertions))]
            let main_window = {
                // Production: localhost HTTP server with COOP/COEP + CORP headers.
                // block_on because setup() is synchronous.
                let port = tauri::async_runtime::block_on(
                    production_frontend::start_local_frontend_server(),
                );
                let url = format!("http://127.0.0.1:{}/index.html", port);

                tracing::info!("Production frontend served at {}", url);

                WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url.parse().unwrap()))
                    .title("Cycletron")
                    .inner_size(1400.0, 900.0)
                    .min_inner_size(900.0, 600.0)
                    .resizable(true)
                    .build()?
            };

            // Keep a reference so the window doesn't get dropped immediately.
            // (Tauri keeps windows alive as long as the handle exists.)
            std::mem::forget(main_window);

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::send_message,
            commands::cancel_message,
            commands::updater_install_kind,
            commands::relaunch_app,
            commands::inspect_pattern,
            commands::analyze_arrangement,
            commands::detect_pattern_length,
            commands::reload_corpus,
            commands::clear_session,
            commands::open_file,
            commands::read_song,
            commands::read_text,
            commands::write_text,
            commands::song_form,
            commands::save_current,
            commands::save_as,
            commands::new_file,
            commands::get_current_file,
            commands::get_recents,
            commands::clear_recents,
            commands::session_undo,
            commands::session_redo,
            commands::get_library_root,
            commands::list_viz_packs,
            commands::set_library_root,
            commands::list_library,
            commands::create_library_folder,
            commands::create_library_file,
            commands::list_library_songs,
            commands::delete_library_path,
            commands::rename_library_path,
            commands::reveal_in_os,
            persistence::autosave_session,
            persistence::restore_session,
            playback::set_playback_state,
            commands::import_midi,
            commands::inspect_midi,
            commands::save_midi_to_library,
            commands::get_user_settings,
            commands::finish_first_run,
            commands::take_whats_new,
            commands::set_user_settings,
            commands::set_provider_key,
            commands::has_provider_key,
            commands::test_provider_connection,
            commands::xai_oauth_status,
            commands::xai_oauth_import_grok_build,
            commands::xai_oauth_start_login,
            commands::xai_oauth_poll_login,
            commands::xai_oauth_logout,
            commands::codex_oauth_status,
            commands::codex_oauth_import_cli,
            commands::codex_oauth_login,
            commands::codex_oauth_logout,
            commands::get_app_info,
            commands::export_audio,
            commands::export_midi,
            commands::list_snapshots,
            commands::read_snapshot,
            commands::get_logs,
            commands::clear_logs,
            commands::log_diagnostic,
            commands::diagnostic_dump,
            commands::set_dock_badge,
            desktop_theme::get_desktop_theme,
            link::link_enable,
            link::link_snapshot,
            link::link_set_tempo,
            osc::osc_configure,
            osc::osc_transport,
            osc::osc_frame,
            sounds::read_audio_file,
            sounds::register_sound_banks,
            sounds::list_sounds,
            sample_sets::list_sample_sets,
            sample_sets::download_sample_set,
            sample_sets::remove_sample_set,
            sample_sets::get_active_sample_set_manifests,
            packs::list_packs,
            packs::enable_pack,
            packs::disable_pack,
            packs::load_enabled_packs,
            packs::packs_dir,
            pack_import::preview_pack_import,
            pack_import::commit_pack_import,
            pack_import::commit_pack_install,
            pack_import::cancel_pack_import,
            midi_input::list_midi_input_devices,
            midi_input::start_midi_input_listening,
            midi_input::stop_midi_input_listening,
            recording::recording_open,
            recording::recording_write,
            recording::recording_close,
            recording::recording_orphans,
            recording::recording_recover,
            video::render_video,
            video::cancel_render_video,
        ])
        .build(context)
        .expect("error while running tauri application")
        .run(|app, event| {
            if matches!(
                event,
                tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
            ) {
                // Commit any in-flight take before we go, so quitting mid-recording
                // still leaves a playable file rather than an orphaned .part.
                app.state::<recording::RecordingState>().commit_all();
                // A render running on its own would outlive the app.
                app.state::<video::VideoState>().cancel();
                // Take the state file with us, so anything watching it doesn't
                // keep reporting a session that has ended.
                playback::remove_state_file(app);
            }
        });
}

#[cfg(test)]
mod command_permission_tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    fn parse_handlers(src: &str) -> BTreeSet<String> {
        let start = src.find("generate_handler![").unwrap();
        let block = &src[start..start + src[start..].find("])").unwrap()];
        block
            .lines()
            .skip(1)
            .filter_map(|l| l.trim().strip_suffix(','))
            .filter_map(|l| l.rsplit("::").next())
            .map(str::to_string)
            .collect()
    }

    fn parse_allow_grants(json_src: &str) -> BTreeSet<String> {
        let v: serde_json::Value = serde_json::from_str(json_src).unwrap();
        v["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.as_str())
            .filter_map(|s| s.strip_prefix("allow-"))
            .map(|s| s.replace('-', "_"))
            .collect()
    }

    /// Enforce exact bidirectional equality across registered Tauri handlers
    /// (`lib.rs`, `render.rs`), `build.rs::COMMANDS`, `capabilities/*.json`,
    /// and tracked `permissions/autogenerated/*.toml`.
    #[test]
    fn every_invoke_handler_is_registered_and_granted() {
        let main_handlers = parse_handlers(include_str!("lib.rs"));
        let render_handlers = parse_handlers(include_str!("render.rs"));
        assert!(
            main_handlers.len() > 50,
            "parsed only {} main handlers",
            main_handlers.len()
        );
        assert!(
            !render_handlers.is_empty(),
            "parsed zero offline-render handlers"
        );

        let default_grants = parse_allow_grants(include_str!("../capabilities/default.json"));
        let render_grants = parse_allow_grants(include_str!("../capabilities/render.json"));
        assert_eq!(
            main_handlers, default_grants,
            "lib.rs handlers vs capabilities/default.json allow-* grants drifted"
        );
        assert_eq!(
            render_handlers, render_grants,
            "render.rs handlers vs capabilities/render.json allow-* grants drifted"
        );

        let build = include_str!("../build.rs");
        let build_cmds: BTreeSet<String> = build
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"')?.strip_suffix("\","))
            .map(str::to_string)
            .collect();
        let all_handlers: BTreeSet<String> =
            main_handlers.union(&render_handlers).cloned().collect();
        assert_eq!(
            all_handlers, build_cmds,
            "registered handlers vs build.rs COMMANDS drifted"
        );

        let autogen_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("permissions/autogenerated");
        let autogen_files: BTreeSet<String> = std::fs::read_dir(&autogen_dir)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                (p.extension().and_then(|s| s.to_str()) == Some("toml"))
                    .then(|| p.file_stem()?.to_str().map(str::to_string))
                    .flatten()
            })
            .collect();
        assert_eq!(
            build_cmds, autogen_files,
            "build.rs COMMANDS vs permissions/autogenerated/*.toml drifted"
        );
    }
}
