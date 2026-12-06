use clap::Parser;

use totality::cli::{Cli, run};

fn main() {
    // Windows needs UTF-8 code pages and VT processing before the TUI draws;
    // Unix terminals need nothing.
    totality::platform::console::init();
    // macOS has no /proc; capture the umask before the async runtime starts
    // worker threads, while calling umask twice is safe.
    totality::tools::write::capture_process_umask();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: cannot start the async runtime: {err}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async {
        let cli = Cli::parse();
        match run(cli).await {
            Ok(code) => std::process::exit(code),
            Err(err) => {
                eprintln!("error: {err:#}");
                std::process::exit(1);
            }
        }
    });
}
