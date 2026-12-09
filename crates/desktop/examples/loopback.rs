//! Loopback benchmark: the real sender against the real receiver, in one
//! process, over `127.0.0.1` — no webview, no network.
//!
//! ```text
//! cargo run --release --example loopback -- <file-or-dir> [options]
//!
//!   --concurrency N     chunks in flight        (default 16, or
//!                       VILSEND_LOOPBACK_CONCURRENCY)
//!   --chunk-size SIZE   bytes, or 512KiB / 2MiB (default 512KiB, or
//!                       VILSEND_LOOPBACK_CHUNK_SIZE)
//!   --port N            receiver port, 0 = any  (default 0, or
//!                       VILSEND_LOOPBACK_PORT)
//!   --data-dir DIR      where staging/state/report are written; the default is
//!                       a fresh directory under the system temp, or
//!                       VILSEND_LOOPBACK_DATA_DIR
//!   --keep              leave the data directory in place for inspection
//! ```
//!
//! The numbers are the application's ceiling, not the link's: a result near the
//! LAN figure says the network was the limit, and a lower one says the app is.
//!
//! The file is left in `<data-dir>/downloads`, so the run also proves the
//! assembled bytes.

use std::path::PathBuf;

use server_frontend_lib::bench::{self, LoopbackConfig, LoopbackResult};

const MIB: f64 = 1024.0 * 1024.0;

#[tokio::main]
async fn main() {
    if let Err(message) = run().await {
        eprintln!("loopback: {message}");
        eprintln!();
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
}

const USAGE: &str = "\
usage: loopback <file-or-dir> [--concurrency N] [--chunk-size SIZE] [--port N] [--data-dir DIR] [--keep]";

struct Cli {
    config: LoopbackConfig,
    keep: bool,
}

async fn run() -> Result<(), String> {
    let cli = parse_args(std::env::args().skip(1))?;

    println!("source:     {}", cli.config.source.display());
    println!(
        "chunk:      {}  concurrency: {}",
        human_bytes(cli.config.chunk_size as u64),
        cli.config.concurrency
    );

    let result = bench::run(cli.config.clone()).await?;

    print_result(&result);

    if !cli.keep {
        let data_dir = cli.config.data_dir.clone().unwrap_or_else(default_data_dir);

        println!();
        println!(
            "data dir:   {} (removed; pass --keep to inspect)",
            data_dir.display()
        );

        if let Err(error) = tokio::fs::remove_dir_all(&data_dir).await {
            eprintln!("could not remove {}: {error}", data_dir.display());
        }
    } else {
        println!();
        println!("data dir:   {} (kept)", data_dir_of(&cli.config).display());
    }

    Ok(())
}

fn print_result(result: &LoopbackResult) {
    println!();
    println!("endpoint:   {}", result.endpoint);
    println!("transfer:   {}", result.transfer_id);

    println!(
        "bytes:      {} in {} chunks, {} retries",
        human_bytes(result.bytes),
        result.chunks,
        result.retries
    );

    if let Some(effective) = result.effective_chunk_size {
        println!("chunk size: {} (planned)", human_bytes(effective));
    }

    println!(
        "wall:       {:.2} s -> {:.1} MiB/s",
        result.wall_seconds, result.wall_mib_s
    );

    if let Some(report_mib_s) = result.report_mib_s {
        println!("sender:     {report_mib_s:.1} MiB/s (acknowledged / upload window)");
    }

    println!();
    println!("chunk latency:");

    if let Some(latency) = &result.chunk_latency {
        println!(
            "  p50 {:>7} ms   p95 {:>7} ms",
            display_option(latency.p50_ms),
            display_option(latency.p95_ms)
        );
    } else {
        println!("  (the sender report carried no chunk timings)");
    }

    println!();
    println!("chunk breakdown:");
    println!(
        "  {:<15} {:>7} {:>9} {:>9} {:>9}",
        "phase", "share", "total s", "p50 ms", "p95 ms"
    );

    for phase in &result.breakdown {
        println!(
            "  {:<15} {:>6}% {:>9} {:>9} {:>9}",
            phase.name,
            display_option(phase.share_percent),
            display_option(phase.total_seconds),
            display_option(phase.p50_ms),
            display_option(phase.p95_ms)
        );
    }

    if let Some(dominant) = &result.dominant {
        println!();
        println!("dominant:   {dominant}");
    }

    println!();
    println!("report:     {}", result.report_path.display());
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Cli, String> {
    let mut source: Option<PathBuf> = None;
    let mut concurrency = env_usize("VILSEND_LOOPBACK_CONCURRENCY").unwrap_or(16);
    let mut chunk_size = env_usize("VILSEND_LOOPBACK_CHUNK_SIZE").unwrap_or(512 * 1024);
    let mut port = env_u16("VILSEND_LOOPBACK_PORT").unwrap_or(0);
    let mut data_dir = std::env::var_os("VILSEND_LOOPBACK_DATA_DIR").map(PathBuf::from);
    let mut keep = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--concurrency" | "-c" => {
                concurrency = parse_usize(&next(&mut args, "--concurrency")?)?;
            }
            "--chunk-size" | "-s" => {
                chunk_size = parse_size(&next(&mut args, "--chunk-size")?)?;
            }
            "--port" => {
                port = next(&mut args, "--port")?
                    .parse()
                    .map_err(|_| "--port must be a number".to_string())?;
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(next(&mut args, "--data-dir")?));
            }
            "--keep" => keep = true,
            "-h" | "--help" => return Err("help requested".into()),
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}"));
            }
            other => {
                if source.is_some() {
                    return Err("only one source path is accepted".into());
                }

                source = Some(PathBuf::from(other));
            }
        }
    }

    let source = source.ok_or_else(|| "a file or directory to send is required".to_string())?;

    if concurrency == 0 {
        return Err("--concurrency must be at least 1".into());
    }

    if chunk_size == 0 {
        return Err("--chunk-size must be at least 1 byte".into());
    }

    Ok(Cli {
        config: LoopbackConfig {
            source,
            chunk_size,
            concurrency,
            port,
            data_dir,
        },
        keep,
    })
}

fn next(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_usize(value: &str) -> Result<usize, String> {
    value
        .parse()
        .map_err(|_| format!("{value:?} is not a number"))
}

/// `1048576`, `512KiB`, `2MiB`, `2 m`. Binary units, because that is what the
/// transfer's own numbers use.
fn parse_size(value: &str) -> Result<usize, String> {
    let trimmed = value.trim();

    let digits: String = trimmed
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();

    if digits.is_empty() {
        return Err(format!("{value:?} is not a size"));
    }

    let number: u64 = digits
        .parse()
        .map_err(|_| format!("{value:?} is not a size"))?;

    let suffix = trimmed[digits.len()..].trim().to_ascii_lowercase();

    let multiplier: u64 = match suffix.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        other => return Err(format!("unknown size suffix {other:?}")),
    };

    let bytes = number
        .checked_mul(multiplier)
        .ok_or_else(|| format!("{value:?} is too large"))?;

    usize::try_from(bytes).map_err(|_| format!("{value:?} is too large"))
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn env_u16(name: &str) -> Option<u16> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn human_bytes(bytes: u64) -> String {
    let mib = bytes as f64 / MIB;

    if mib >= 1024.0 {
        format!(", {:.2} GiB", mib / 1024.0)
    } else {
        format!("{mib:.1} MiB")
    }
}

fn display_option(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.1}"))
        .unwrap_or_else(|| "-".into())
}

fn default_data_dir() -> PathBuf {
    std::env::temp_dir().join(format!("vilsend-loopback-{}", std::process::id()))
}

fn data_dir_of(config: &LoopbackConfig) -> PathBuf {
    config.data_dir.clone().unwrap_or_else(default_data_dir)
}
