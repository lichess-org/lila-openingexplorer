mod pgn;
mod time_control;

use std::{
    fs::{self, File},
    io::{self, BufWriter, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use parquet::{
    basic::{Compression, ZstdLevel},
    file::writer::SerializedFileWriter,
};
pub use pgn::BroadcastVisitor;
use pgn_reader::Reader as PgnReader;
use rustc_hash::FxHashSet;
use sha2::{Digest, Sha256};
pub use time_control::speed_from_time_control;

use crate::{
    packed::{GameId, LichessGame, Month},
    parquet::GameColumns,
};

pub struct Config {
    pub threads: usize,
    pub row_group_len: usize,
    /// Zstd level for meta data columns, or 0 for no compression.
    pub zstd_level: i32,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub games: u64,
    /// Games with fewer than two plies.
    pub unplayed: u64,
    /// Games without a known result (ongoing or abandoned).
    pub unfinished: u64,
    /// Games played by engines.
    pub engines: u64,
    /// Games identical to an earlier one (players, date, result, moves), like
    /// the same game in several broadcasts.
    pub duplicates: u64,
    pub invalid: u64,
    /// Games kept with their moves up to an illegal move.
    pub truncated: u64,
    /// Games with the speed from the clocks, without a usable `TimeControl`.
    pub speed_from_clocks: u64,
    /// Games with the speed from another reading of an ambiguous
    /// `TimeControl`, the one that fits the clocks.
    pub time_controls_reread: u64,
    /// Ratings dropped for players without a FIDE id.
    pub dropped_ratings: u64,
    /// Ratings dropped for being higher than any FIDE rating.
    pub implausible_ratings: u64,
}

/// Collects PGN files (`.pgn` or `.pgn.zst`) from paths, directories sorted
/// by file name, which is chronological for the monthly dumps
/// (`lichess_db_broadcast_yyyy-mm.pgn.zst`).
pub fn collect_pgns(paths: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut pgns = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut files: Vec<PathBuf> = fs::read_dir(path)?
                .map(|entry| entry.map(|e| e.path()))
                .filter(|path| {
                    path.as_ref().is_ok_and(|path| {
                        let name = path.to_string_lossy();
                        name.ends_with(".pgn") || name.ends_with(".pgn.zst")
                    })
                })
                .collect::<io::Result<_>>()?;
            files.sort();
            pgns.extend(files);
        } else {
            pgns.push(path.clone());
        }
    }
    Ok(pgns)
}

/// The month of a monthly dump, from a file name ending in `_yyyy-mm.pgn`
/// or `_yyyy-mm.pgn.zst`.
pub fn dump_month(path: &Path) -> Option<Month> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".pgn.zst")
        .or_else(|| name.strip_suffix(".pgn"))?;
    let (_, date) = stem.rsplit_once('_')?;
    let (year, month) = date.split_once('-')?;
    Month::from_year_and_month(year.parse().ok()?, month.parse().ok()?).ok()
}

struct Parsed {
    games: Vec<LichessGame>,
    stats: Stats,
    errors: Vec<String>,
}

fn read_pgn(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    if path.extension().is_some_and(|ext| ext == "zst") {
        zstd::Decoder::new(file)?.read_to_end(&mut bytes)?;
    } else {
        io::BufReader::new(file).read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

fn parse_file(path: &Path) -> io::Result<Parsed> {
    let bytes = read_pgn(path)?;
    let month = dump_month(path);
    let mut parsed = Parsed {
        games: Vec::new(),
        stats: Stats::default(),
        errors: Vec::new(),
    };
    let mut reader = PgnReader::new(&bytes[..]);
    for game in reader.read_games(&mut BroadcastVisitor { month }) {
        let game = game?;
        if !game.has_result() {
            parsed.stats.unfinished += 1;
            continue;
        }
        if game.is_engine_game() {
            parsed.stats.engines += 1;
            continue;
        }
        if game.plies() < 2 {
            parsed.stats.unplayed += 1;
            continue;
        }
        match game.into_game(month) {
            Ok(converted) => {
                parsed.games.push(converted.game);
                parsed.stats.games += 1;
                parsed.stats.truncated += u64::from(converted.truncated);
                parsed.stats.speed_from_clocks += u64::from(converted.speed_from_clocks);
                parsed.stats.time_controls_reread += u64::from(converted.time_control_reread);
                parsed.stats.dropped_ratings += converted.dropped_ratings;
                parsed.stats.implausible_ratings += converted.implausible_ratings;
            }
            Err(err) => {
                parsed.stats.invalid += 1;
                parsed.errors.push(err.to_string());
            }
        }
    }
    Ok(parsed)
}

/// Identity of a game for finding duplicates.
fn content_key(game: &LichessGame) -> [u8; 16] {
    let mut hasher = Sha256::new();
    for part in [
        game.players.white.name.as_bytes(),
        game.players.black.name.as_bytes(),
        game.outcome.as_str().as_bytes(),
        game.setup
            .as_ref()
            .map_or(&b""[..], |setup| setup.as_bytes()),
        &game.moves.0,
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    let mut date = Vec::new();
    game.date.pack(&mut date);
    hasher.update(&date);
    hasher.finalize()[..16].try_into().expect("16 bytes")
}

fn compression(zstd_level: i32) -> Compression {
    if zstd_level == 0 {
        Compression::UNCOMPRESSED
    } else {
        Compression::ZSTD(ZstdLevel::try_new(zstd_level).expect("valid zstd level"))
    }
}

/// Converts the broadcast dumps to a parquet file. The database is small,
/// so all games are collected in memory: duplicates are dropped (keeping
/// the first), then the games are ordered by month (stable, so in the order
/// of the files otherwise), as entries expect game indexes chronological by
/// month. Broadcast games have no lichess ids, so the id of each game is its
/// row (`GameId::new(row)`), which is also its `GameIndex`.
pub fn convert(pgns: &[PathBuf], out: &Path, config: &Config) -> io::Result<Stats> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<io::Result<Parsed>>>> =
        Mutex::new((0..pgns.len()).map(|_| None).collect());
    thread::scope(|s| {
        for _ in 0..config.threads.clamp(1, pgns.len().max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = pgns.get(i) else { break };
                    let result = parse_file(path).map_err(|err| {
                        io::Error::new(err.kind(), format!("{}: {err}", path.display()))
                    });
                    results.lock().expect("results")[i] = Some(result);
                }
            });
        }
    });

    let mut total = Stats::default();
    let mut seen: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut games = Vec::new();
    for (path, result) in pgns.iter().zip(results.into_inner().expect("results")) {
        let parsed = result.expect("parsed")?;
        for err in &parsed.errors {
            eprintln!("{}: skipping game: {err}", path.display());
        }
        total.unplayed += parsed.stats.unplayed;
        total.unfinished += parsed.stats.unfinished;
        total.engines += parsed.stats.engines;
        total.invalid += parsed.stats.invalid;
        total.truncated += parsed.stats.truncated;
        total.speed_from_clocks += parsed.stats.speed_from_clocks;
        total.time_controls_reread += parsed.stats.time_controls_reread;
        total.dropped_ratings += parsed.stats.dropped_ratings;
        total.implausible_ratings += parsed.stats.implausible_ratings;
        for game in parsed.games {
            if seen.insert(content_key(&game)) {
                games.push(game);
            } else {
                total.duplicates += 1;
            }
        }
        log::info!("{}: {} games so far", path.display(), games.len());
    }
    games.sort_by_key(|game| game.date.earliest_month());
    total.games = games.len() as u64;

    let properties = Arc::new(
        GameColumns::properties()
            .set_compression(compression(config.zstd_level))
            .build(),
    );
    let mut writer = SerializedFileWriter::new(
        BufWriter::with_capacity(4 << 20, File::create(out)?),
        GameColumns::schema(),
        properties,
    )?;
    let mut columns = GameColumns::default();
    for (row, game) in games.into_iter().enumerate() {
        columns.push(GameId::new(row as u64).expect("valid game id"), game);
        if columns.len() >= config.row_group_len {
            columns.write_row_group(&mut writer)?;
            columns.clear();
        }
    }
    if !columns.is_empty() {
        columns.write_row_group(&mut writer)?;
    }
    writer.close()?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dump_month() {
        assert_eq!(
            dump_month(Path::new("/x/lichess_db_broadcast_2026-09.pgn.zst")),
            Month::from_year_and_month(2026, 9).ok()
        );
        assert_eq!(
            dump_month(Path::new("lichess_db_broadcast_2020-01.pgn")),
            Month::from_year_and_month(2020, 1).ok()
        );
        assert_eq!(dump_month(Path::new("games.pgn")), None);
    }
}
