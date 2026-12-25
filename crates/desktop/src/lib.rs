mod app;
mod commands;
mod error;
mod events;
#[cfg(test)]
mod golden;
mod models;
mod services;
mod state;
mod transfer;
mod utils;
mod websocket;

/// The wire-touching pieces, exposed for the integration tests in `tests/`.
///
/// `tests/compat_v1.rs` runs the **real** v1 sender path — the real header set
/// from [`wire::http_client`], the real frozen crypto from [`wire::crypto`] —
/// against a receiver built from the frozen v1 schema, so that the compatibility
/// floor is asserted against the actual code rather than against a
/// re-implementation of it inside the test. An integration test is a separate
/// crate and is compiled without `--cfg test`, so `#[cfg(test)]` cannot reach
/// these, and the modules they live in are private.
///
/// **This is not an API surface.** It is `#[doc(hidden)]`, nothing outside
/// `tests/` should use it, and Phase 5 replaces it with the `vilsend-sdk`
/// facade. It exists only because "the test re-implements the thing it is
/// testing" is not a test.
#[doc(hidden)]
pub mod wire {
    pub use crate::models::chunk::ChunkJob;
    pub use crate::transfer::{compression, crypto, http_client, integrity, session, upload};

    #[cfg(feature = "protocol-v2")]
    pub use crate::transfer::crypto_v2;

    // The v2 wire framing: the codec and the two structured bodies. Exported
    // here for the same reason `crypto_v2` is — an integration test is a
    // separate crate, so `#[cfg(test)]` cannot reach it. It has no consumer in
    // the transfer path yet; the framed session that will call it is the rest of
    // stage 1b, and until then this is a tested, unlinked wire format, which is
    // the same state `crypto_v2` shipped in.
    #[cfg(feature = "protocol-v2")]
    pub use crate::transfer::frame;
}

/// The headless loopback benchmark, exposed for `examples/loopback.rs`.
///
/// An example is a separate crate and cannot reach the private modules, so the
/// driver lives in the library and the example only parses arguments and prints
/// the result. Nothing in the application calls this.
#[doc(hidden)]
pub mod bench;

use services::local_transfer_file_service::LocalTransferFileService;
use sqlx::sqlite::SqlitePoolOptions;

use std::sync::Arc;

use app::AppState;

use tauri_plugin_log::{log, Builder as LogBuilder, Target, TargetKind};

use commands::auth::{
    cancel_desktop_auth, clear_all, delete_tunnel_hostname, delete_tunnel_token, get_auth_status,
    get_auth_token, get_connection_status, get_default_download_location, get_tunnel_hostname,
    get_tunnel_token, logout, save_tunnel_hostname, save_tunnel_token, send_message,
    set_default_download_location, start_desktop_auth, start_websocket, stop_websocket,
};

use commands::transfer_commands::{
    build_transport_manifest, cancel_received_transfer, cancel_transfer, get_transfer_status,
    interrupted_transfers, open_received_file, pause_transfer, received_chunk_count,
    resume_transfer, set_transfer_auth_expectations, start_transfer,
};

#[cfg(feature = "enable-updater")]
use services::updates_service::handle_pending_update;

use commands::local_transfer_commands::{
    check_local_transfer_exists, delete_local_transfer_file, delete_local_transfer_files,
    get_local_transfer_files, save_local_transfer_file,
};

use commands::cloudflared::{cloudflared_status, start_cloudflared_cmd, stop_cloudflared_cmd};
use commands::device::{create_device_identity, detect_device_type};

use state::cloudflared_state::Cloudflared;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::Manager;

use utils::config::AppConfig;

use crate::services::KeyringService;

fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn stop_cloudflared<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let state = app.state::<Cloudflared>();
    let mut guard = match state.process.lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };

    if let Some(mut child) = guard.take() {
        tracing::info!("Stopping cloudflared...");
        let _ = child.kill();
        let _ = child.wait();
        tracing::info!("cloudflared stopped");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    /*
     * The single-instance plugin must be registered before any other plugin.
     *
     * On Windows and Linux a `vilsend://` deep link is delivered by launching
     * the executable with the URL as an argument. Without this, completing
     * sign-in in the browser would spawn a second copy of the app instead of
     * completing the flow in the instance that started it. The `deep-link`
     * feature forwards the URL on to the deep-link plugin.
     */
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let builder =
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main_window(app);
        }));

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let builder = tauri::Builder::default();

    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin({
            /*
             * Trace is a development level: it records request and payload
             * detail that a shipped build should not be writing to disk. Debug
             * builds keep it; release builds log at Info.
             */
            let level = if cfg!(debug_assertions) {
                log::LevelFilter::Trace
            } else {
                log::LevelFilter::Info
            };

            LogBuilder::default()
                .level(level)
                // tungstenite traces every frame (including PING/PONG) at Trace.
                .level_for("tungstenite", log::LevelFilter::Debug)
                .targets([
                    // Log file
                    Target::new(TargetKind::LogDir {
                        file_name: Some("app".into()),
                    }),
                    // Console (cargo tauri dev)
                    Target::new(TargetKind::Stdout),
                ])
                .build()
        })
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_secure_storage::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            utils::crypto_backend::log_aes_backend();

            // tracing::info!("Executable: {:?}", app.path().executable()?);
            /*
             * Application config
             */

            /*
             * Devtools belong to development only.
             *
             * `open_devtools` does not exist in a release build unless the
             * Tauri `devtools` feature is enabled, and this crate does not
             * enable it — so the release build has no inspector at all, and a
             * release binary never opens one automatically.
             */
            #[cfg(all(desktop, debug_assertions))]
            {
                let window = app
                    .get_webview_window("main")
                    .expect("main window not found");

                window.open_devtools();
            }

            let config = if cfg!(debug_assertions) {
                AppConfig::development()
            } else {
                AppConfig::production()
            };
            let app_data_dir = app.path().app_data_dir()?;

            std::fs::create_dir_all(&app_data_dir)?;

            let database_path = app_data_dir.join("transfer.db");

            /*
             * The event port (ADR-0012).
             *
             * One sink is built here and shared by everything that emits: the
             * upload manager and the receiver. It is a thin wrapper over the
             * app handle, so there is nothing to keep per-consumer.
             */
            let events: Arc<dyn vilsend_core::EventSink> =
                Arc::new(events::TauriEventSink::new(app.handle().clone()));

            let database_url = format!("sqlite:{}?mode=rwc", database_path.to_string_lossy());

            let pool = tauri::async_runtime::block_on(async {
                SqlitePoolOptions::new()
                    .max_connections(5)
                    .connect(&database_url)
                    .await
                    .expect("Failed to connect sqlite database")
            });
            let local_transfer_service = Arc::new(tauri::async_runtime::block_on(async {
                LocalTransferFileService::new(pool).await
            }));
            let (app_state, rx) = AppState::new(
                app.handle().clone(),
                Arc::clone(&events),
                config,
                local_transfer_service.clone(),
                // Where the sender's transfer state survives a restart. Beside
                // the receiver's, but a separate directory: the two are
                // different records with different lifecycles.
                app_data_dir.join("transfer_state"),
            );

            let app_state = Arc::new(app_state);

            /*
             * Resume the desktop session from secure storage.
             *
             * This runs to completion before the webview can call
             * `get_auth_status`, so a user who has already signed in opens
             * straight into the app rather than being shown the sign-in screen
             * on every launch. It reads the local keychain only — no network —
             * so a slow or absent connection cannot delay startup.
             */
            {
                let restored = tauri::async_runtime::block_on(app_state.oauth_service.restore());

                tracing::info!(
                    target: "auth",
                    event = "session_restore_checked",
                    restored,
                    "checked secure storage for a previous desktop session"
                );
            }

            #[cfg(feature = "enable-updater")]
            {
                let update_app = app.handle().clone();
                let dispatcher = Arc::clone(&app_state.event_dispatcher);

                tauri::async_runtime::spawn(async move {
                    handle_pending_update(update_app, dispatcher).await;
                });
            }

            let dispatcher2 = Arc::clone(&app_state.event_dispatcher);

            // Held for the receiver once it exists below: a backend
            // `CANCEL_TRANSFER` for a download has to reach it.
            let cancel_dispatcher = Arc::clone(&app_state.event_dispatcher);

            /*
             * Start transfer event listener
             */

            tauri::async_runtime::spawn(async move {
                dispatcher2.listen_transfer_events(rx).await;
            });

            app.manage(app_state);

            /*
             * Make SQLite service globally available
             */
            app.manage(local_transfer_service.clone());

            /*
             * Cloudflared state
             */
            app.manage(Cloudflared::new());

            /*
             * Desktop OAuth: `vilsend://auth/callback`
             *
             * Registered only after `app.manage(app_state)` above, because the
             * callback handler resolves `AppState` from the app handle. The
             * listener runs on the multithreaded async runtime, so registering
             * it earlier would allow a callback to race setup and panic on an
             * unmanaged state.
             *
             * The browser redirects to the registered custom scheme; the OS
             * hands the URL to this process, and Rust completes the token
             * exchange. The webview never sees the authorization code.
             */
            {
                use tauri_plugin_deep_link::DeepLinkExt;

                let handle = app.handle().clone();

                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        let handle = handle.clone();

                        tauri::async_runtime::spawn(async move {
                            commands::auth::handle_auth_callback(handle, url).await;
                        });
                    }
                });

                // Launch-time callback, e.g. the app was closed while the user
                // was in the browser. The in-memory PKCE verifier is gone in
                // that case, so the callback fails cleanly and the UI asks the
                // user to try again rather than hanging.
                match app.deep_link().get_current() {
                    Ok(Some(urls)) => {
                        let handle = app.handle().clone();

                        for url in urls {
                            let handle = handle.clone();

                            tauri::async_runtime::spawn(async move {
                                commands::auth::handle_auth_callback(handle, url).await;
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(
                            target: "auth",
                            %error,
                            "could not read the launch deep link"
                        );
                    }
                }

                // In development the app is not installed, so Windows and Linux
                // have no registry entry for the scheme. Register it so
                // `npm run tauri dev` can receive callbacks; in a bundled build
                // the installer writes the entry instead.
                #[cfg(all(debug_assertions, any(target_os = "windows", target_os = "linux")))]
                if let Err(error) = app.deep_link().register_all() {
                    tracing::warn!(
                        target: "auth",
                        %error,
                        "could not register the vilsend:// scheme for development"
                    );
                }
            }

            /*
             * Transfer storage
             */
            let transfer_root = app_data_dir.join("transfers");

            /*
             * Local receiver server
             */
            let receiver_state = transfer::writer::ReceiverState::new(
                Arc::new(transfer::writer::TauriReceiverHost::new(
                    app.handle().clone(),
                )),
                Arc::clone(&events),
                transfer_root,
            );

            // Held for the cleanup task below, which outlives the server's copy.
            let cleanup_state = receiver_state.clone();

            // The shell cancels a transfer it is receiving through this same
            // state, so the UI can stop a download without a sender involved.
            app.manage(receiver_state.clone());

            // The backend's `CANCEL_TRANSFER` reaches the receiver the same way.
            cancel_dispatcher.attach_receiver(receiver_state.clone());

            // Held for the stall watchdog below, which outlives the server's copy.
            let watchdog_state = receiver_state.clone();
            let watchdog_dispatcher = Arc::clone(&cancel_dispatcher);

            tauri::async_runtime::spawn(async move {
                // Overridable so a benchmark or a second instance can coexist
                // with an installed one; the shipped value is the default.
                let port = std::env::var("VILSEND_RECEIVER_PORT")
                    .ok()
                    .and_then(|value| value.trim().parse::<u16>().ok())
                    .unwrap_or(transfer::constants::RECEIVER_PORT);

                let address = std::net::SocketAddr::from(([0, 0, 0, 0], port));

                match tokio::net::TcpListener::bind(address).await {
                    Ok(listener) => {
                        tracing::info!("Transfer receiver started");

                        let router = transfer::writer::router(receiver_state);

                        if let Err(error) = axum::serve(listener, router).await {
                            tracing::error!(
                                %error,
                                "transfer receiver stopped"
                            );
                        }
                    }

                    Err(error) => {
                        tracing::error!(
                            %error,
                            "could not start transfer receiver"
                        );
                    }
                }
            });

            /*
             * Partial transfers that nobody came back for.
             *
             * A transfer leaves its chunks on disk so that it can be resumed;
             * once nobody is coming back for it they are just disk. The sweep
             * runs once at startup and then on an interval, and never touches a
             * transfer the receiver still has a live session for — see
             * `transfer::cleanup`.
             */
            let ttl = transfer::cleanup::ttl_from_env();

            tracing::info!(
                ttl_secs = ttl.as_secs(),
                "abandoned transfers will be removed after this long"
            );

            tauri::async_runtime::spawn(async move {
                transfer::writer::run_cleanup(
                    cleanup_state,
                    ttl,
                    transfer::cleanup::SWEEP_INTERVAL,
                )
                .await;
            });

            /*
             * The receiver's own interruption detector.
             *
             * Both sides report the interruptions they see. For the receiver
             * that is silence: the sender simply stops sending, and without
             * this the transfer would sit in `Downloading` until the TTL sweep.
             * Reporting it as interrupted is what lets the user resume from the
             * backend instead of starting over.
             */
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(transfer::constants::DOWNLOAD_STALL_CHECK_INTERVAL).await;

                    for transfer_id in watchdog_state
                        .interrupt_stalled(transfer::constants::DOWNLOAD_STALL_TIMEOUT)
                        .await
                    {
                        if let Err(error) = watchdog_dispatcher
                            .notify_transfer_interrupted(
                                &transfer_id,
                                "the sender stopped sending; the transfer can be resumed",
                            )
                            .await
                        {
                            tracing::warn!(
                                %transfer_id,
                                %error,
                                "could not report an interrupted transfer"
                            );
                        }
                    }
                }
            });

            /*
             * Log the stored tunnel hostname so a startup can confirm what the
             * app will advertise without opening the UI. A missing hostname is
             * expected before onboarding, so it is logged as a warning.
             */
            match KeyringService::get_hostname(app.handle()) {
                Ok(hostname) => {
                    tracing::info!(
                        target: "keyring",
                        hostname = %hostname,
                        "Loaded tunnel hostname"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        target: "keyring",
                        %error,
                        "Tunnel hostname not found"
                    );
                }
            }

            // System tray: the app keeps running hidden when its window is closed.
            let show_item = MenuItem::with_id(app, "show", "Show Vilsend", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&show_item, &quit_item])?;

            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().expect("app icon missing").clone())
                .tooltip("Vilsend")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => show_main_window(app),
                    "quit" => {
                        stop_cloudflared(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_desktop_auth,
            cancel_desktop_auth,
            get_auth_status,
            get_auth_token,
            logout,
            start_websocket,
            stop_websocket,
            send_message,
            get_connection_status,
            save_tunnel_token,
            get_tunnel_token,
            delete_tunnel_token,
            get_default_download_location,
            set_default_download_location,
            start_transfer,
            build_transport_manifest,
            pause_transfer,
            resume_transfer,
            cancel_transfer,
            cancel_received_transfer,
            received_chunk_count,
            interrupted_transfers,
            set_transfer_auth_expectations,
            get_transfer_status,
            open_received_file,
            save_tunnel_hostname,
            get_tunnel_hostname,
            delete_tunnel_hostname,
            start_cloudflared_cmd,
            stop_cloudflared_cmd,
            cloudflared_status,
            clear_all,
            create_device_identity,
            save_local_transfer_file,
            get_local_transfer_files,
            delete_local_transfer_files,
            delete_local_transfer_file,
            check_local_transfer_exists,
            detect_device_type
        ])
        // .run(tauri::generate_context!())
        // .expect("error while running tauri application");
        .on_window_event(|window, event| match event {
            // Closing the main window hides it to the tray; only Quit exits.
            tauri::WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                api.prevent_close();
                let _ = window.hide();
            }
            tauri::WindowEvent::Destroyed => stop_cloudflared(window.app_handle()),
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
