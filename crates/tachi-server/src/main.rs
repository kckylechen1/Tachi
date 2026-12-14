use rusqlite::ffi;
use tachi_bootstrap::cli::Commands;

fn main() {
    if std::env::var_os("TACHI_DAEMON_SQLITE_MEMSTATUS").as_deref() == Some("0".as_ref()) {
        // Only opt-in launches pay for a second parse. Use the real grammar:
        // --daemon can also precede an unrelated CLI subcommand.
        let cli = tachi_bootstrap::parse_cli();
        if cli.daemon && matches!(cli.command, None | Some(Commands::Serve)) {
            // SAFETY: single-threaded executable startup, before SQLite initialization
            // or any other SQLite call. SQLITE_CONFIG_MEMSTATUS takes one C int.
            let rc =
                unsafe { ffi::sqlite3_config(ffi::SQLITE_CONFIG_MEMSTATUS, 0 as std::ffi::c_int) };
            if rc == ffi::SQLITE_OK {
                eprintln!("daemon: SQLite memory accounting disabled (SQLITE_CONFIG_MEMSTATUS=0)");
            } else {
                eprintln!(
                    "daemon: SQLITE_CONFIG_MEMSTATUS failed (rc={rc}), keeping SQLite defaults"
                );
            }
        }
    }
    tachi_server::run_cli();
}
