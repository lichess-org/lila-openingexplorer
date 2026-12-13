use std::{path::PathBuf, process, thread};

use clap::Parser;
use lila_openingexplorer4::{
    broadcasts_to_parquet::{Config, collect_pgns, convert},
    util::zstd_level,
};
use tikv_jemallocator::Jemalloc;

#[global_allocator]
static ALLOC: Jemalloc = Jemalloc;

/// Converts the monthly broadcast dumps of https://database.lichess.org/
/// (`.pgn.zst` or `.pgn` files, or directories of them, in sorted order) to a
/// single parquet file with the schema of masters_to_parquet, plus the
/// broadcast name and the game url.
///
/// Broadcast games have no lichess game ids: each game gets its row as id.
/// Games are ordered by month (of `UTCDate`, or else `Date`, or else the
/// dump). Moves after an illegal move (often errors of electronic boards) are
/// dropped. Games with fewer than two plies, without a result, that cannot be
/// parsed, or that repeat an earlier game (same players, date, result and
/// moves) are skipped.
#[derive(Parser)]
struct Args {
    #[clap(required = true)]
    paths: Vec<PathBuf>,
    /// Output parquet file.
    #[clap(long)]
    out: PathBuf,
    /// Threads to use. Defaults to the available parallelism minus two.
    #[clap(long)]
    threads: Option<usize>,
    /// Games per row group.
    #[clap(long, default_value = "100000")]
    row_group_len: usize,
    /// Zstd level for meta data columns in the produced parquet file, or 0
    /// for no compression.
    #[clap(long, default_value = "9", value_parser = zstd_level())]
    zstd_level: i32,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::new().filter_or("RUST_LOG", "info")).init();
    let args = Args::parse();

    let config = Config {
        threads: args.threads.unwrap_or_else(|| {
            thread::available_parallelism()
                .map_or(1, |n| n.get())
                .saturating_sub(2)
                .max(1)
        }),
        row_group_len: args.row_group_len,
        zstd_level: args.zstd_level,
    };

    let result = collect_pgns(&args.paths).and_then(|pgns| convert(&pgns, &args.out, &config));
    match result {
        Ok(stats) => println!(
            "{} games ({} truncated at an illegal move, {} with the speed from clocks, {} with an ambiguous time control read to fit the clocks, {} ratings without FIDE id and {} implausibly high ratings dropped), {} unplayed skipped, {} unfinished skipped, {} engine games skipped, {} duplicates skipped, {} invalid skipped",
            stats.games,
            stats.truncated,
            stats.speed_from_clocks,
            stats.time_controls_reread,
            stats.dropped_ratings,
            stats.implausible_ratings,
            stats.unplayed,
            stats.unfinished,
            stats.engines,
            stats.duplicates,
            stats.invalid
        ),
        Err(err) => {
            eprintln!("error: {err}");
            process::exit(1);
        }
    }
}
