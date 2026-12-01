//! Thin Tauri shell: tray, global shortcut, windows. Conversion logic lives in `engine`.

mod applog;
mod commands;
mod debuginfo;
mod notify;
mod packs;
mod settings;
mod shell;
mod tray;
mod updater;

use std::path::Path;

use tauri::{Manager, RunEvent};
use tauri_plugin_autostart::MacosLauncher;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        // Must be the first plugin. A second launch (e.g. "Open with Rupantar") lands here
        // instead of starting another process, and its file arguments are forwarded.
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            let files = shell::files_from_args(argv.get(1..).unwrap_or(&[]), Some(Path::new(&cwd)));
            shell::summon(app, files);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        // Used only from Rust (`updater.rs`); no `updater:` permission is granted to the webview.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .invoke_handler(tauri::generate_handler![
            commands::list_operations,
            commands::run_operation,
            commands::cancel_operation,
            commands::preview_image,
            commands::describe_files,
            commands::pick_files,
            commands::frontend_ready,
            commands::hide_radial,
            commands::set_hide_on_blur,
            commands::get_settings,
            commands::set_shortcut,
            commands::set_autostart,
            commands::app_info,
            commands::open_link,
            debuginfo::debug_info,
            packs::pack_status,
            packs::install_pack,
            packs::cancel_pack,
            packs::remove_pack,
            packs::third_party_notices,
            updater::check_update,
            updater::pending_update,
            updater::install_update,
            updater::set_update_check,
        ])
        .on_window_event(shell::on_window_event)
        .setup(|app| {
            // Tray-resident: no Dock icon on macOS.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            if let Ok(dir) = app.path().app_data_dir() {
                applog::init(dir.join("logs"));
            }
            crate::log!("Rupantar {} starting", app.package_info().version);
            app.handle().plugin(tauri_plugin_global_shortcut::Builder::new().build())?;
            packs::sweep(app.handle());
            if shell::is_elevated() {
                crate::log!("running elevated (administrator); drag-and-drop from Explorer is blocked by Windows");
            }
            app.manage(shell::Shell::new());
            app.manage(commands::Engine::new(shell::engine_config(app.handle())));
            app.manage(commands::Runs::default());
            app.manage(packs::PackJobs::default());
            app.manage(notify::LastResult::default());
            app.manage(updater::Updates::default());
            notify::init(app.handle());

            let handle = app.handle();
            let saved = settings::load(handle);
            if let Err(e) = shell::register_shortcut(handle, &saved.shortcut) {
                crate::log!("{e}; falling back to {}", settings::DEFAULT_SHORTCUT);
                if let Err(e) = shell::register_shortcut(handle, settings::DEFAULT_SHORTCUT) {
                    crate::log!("{e}");
                }
            }
            if let Err(e) = shell::apply_autostart(handle, saved.autostart) {
                crate::log!("could not update autostart: {e}");
            }
            tray::build(handle)?;
            updater::start(handle);

            // Files passed on the very first launch ("Open with Rupantar").
            let args: Vec<String> = std::env::args().skip(1).collect();
            let files = shell::files_from_args(&args, None);
            if !files.is_empty() {
                shell::summon(handle, files);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Rupantar");

    app.run(|_app, event| {
        // Closing every window must not quit a tray app; only the tray's Quit does (exit code Some).
        if let RunEvent::ExitRequested { api, code, .. } = event {
            if code.is_none() {
                api.prevent_exit();
            }
        }
    });
}
