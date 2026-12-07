//! IF-follow paper trading. One program, several commands; see `if-follow help`.
mod bot;
mod clock;
mod conf;
mod engine;
mod net;
mod nightly;
mod page;
mod panel;
mod seed;
mod selftest;
mod web;

const HELP: &str = "if-follow <command>

  daemon             run the paper-trading loop and serve the status page (what the service runs)
  nightly [..]       after-close job: append the day, refit when due, write the stock list
                     --stored  build the list from the data on hand     --force  rebuild
                     --asof DATE  print the list for a past day          --refit-check  compare a refit with the stored model
  status             what the daemon is doing right now
  selftest           simulated sessions, no network (47 checks)

  load-panel [DIR]   one-time load of the stock panel from seed/panel
  init-state         one-time load of the signal state from seed/
  catchup-futures    fill the futures days since the seed from the 5-minute K-line
  catchup-panel      fill the stock days since the seed from the per-day market report (--check: only show them)
  export-seed        maintenance: write the databases back out as seed/

The data folder is ./data (or $IF_HOME/data); settings come from the environment or ./.env (IF_PORT, IF_WEB, PANEL_DB, LIVE_DB).";

fn done(r: conf::R<()>, what: &str) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{what} failed: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // one-shot commands end quietly when their output is cut short (`| head`); the daemon keeps ignoring the signal
    #[cfg(unix)]
    if args.first().map(|s| s.as_str()) != Some("daemon") {
        extern "C" {
            fn signal(sig: i32, handler: usize) -> usize;
        }
        unsafe {
            signal(13, 0); // SIGPIPE, SIG_DFL
        }
    }
    let code = match args.first().map(|s| s.as_str()).unwrap_or("help") {
        "daemon" => bot::run(),
        "nightly" => nightly::run(rest),
        "catchup-panel" => nightly::catchup(rest),
        "status" => done(seed::status(), "status"),
        "selftest" => selftest::run(rest),
        "load-panel" => done(seed::load_panel(rest), "load-panel"),
        "init-state" => done(seed::init_state(), "init-state"),
        "catchup-futures" => done(seed::catchup_futures(), "catchup-futures"),
        "export-seed" => done(seed::export_seed(), "export-seed"),
        "version" | "--version" | "-V" => {
            println!("if-follow {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            0
        }
        other => {
            eprintln!("unknown command {other}\n\n{HELP}");
            2
        }
    };
    std::process::exit(code);
}
