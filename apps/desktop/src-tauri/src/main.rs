#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(code) = rd_desktop_lib::try_run_service_cli_mode() {
        std::process::exit(code);
    }
    rd_desktop_lib::run()
}
