# lila-openingexplorer

Opening explorer for lichess.org, indexing billions of
chess games (currently ~500 billion positions from rated games across all
variants, and growing). Featuring:

* `/masters`, a database of master games
* `/lichess`, [rated games from Lichess itself](https://database.lichess.org/)
* `/broadcasts`, over-the-board games relayed by [Lichess broadcasts](https://lichess.org/broadcast)
* `/player`, an on-demand database of [openings by player](https://lichess.org/@/lichess/blog/announcing-the-personal-opening-explorer/YXMPxxMA)
* [Curated opening names](https://github.com/lichess-org/chess-openings)

## API

See the [Lichess API reference](https://lichess.org/api#tag/opening-explorer).

## Serving

### What to expect?

Production easily handles the current peak usage of ~150 requests per second
split across `/lichess`, `/masters` and `/player` on this hardware:

* AMD Ryzen 5 PRO 3600 (12 threads @ 3.6 GHz)
* 128 GiB RAM
* 4x HGST HUS726T6TAL (5.46 TiB) in RAID 10
* 2x WDC CL SN720 SDAQNTW-512G-2000 (477 GiB) in RAID 1

### Preparation

Build the [Rust](https://rust-lang.org/tools/install/) binaries
(also needs `libclang-dev`):

```sh
cargo build --release
B=target/release
```

Use the [Hugging Face CLI](https://huggingface.co/docs/huggingface_hub/guides/cli)
to download [prepared SSTs](https://huggingface.co/buckets/nfiekas/opening-explorer-lichess) (~2.5 TiB)
or see indexing instructions below. Example:

```sh
hf sync hf://buckets/nfiekas/opening-explorer-lichess/2026-11-v2 /data/hdd/lichess/bucket/2026-11-v2 --exclude "*.parquet"
```

### Start servers

Create the database directories. The SST files are hard-linked, so each
database must be on the same file system as its SSTs:

```sh
$B/explorer ingest --if-missing --db /data/hdd/lichess/db/2026-11-v2 --sst /data/hdd/lichess/bucket/2026-11-v2
$B/explorer ingest --if-missing --db /data/hdd/masters/db/2026-11 --sst /data/hdd/masters/sst/2026-11
$B/explorer ingest --if-missing --db /data/hdd/broadcasts/db/2026-11 --sst /data/hdd/broadcasts/sst/2026-11
```

Serve them:

```sh
$B/explorer lichess --db /data/hdd/lichess/db/2026-11-v2 \
    --bind 127.0.0.1:9002 --admin-bind 127.0.0.1:9102 \
    --cors \
    --cache 16g --pin-metadata \
    --parallel-fetch --blocking-threads 16 \
    --no-blacklist
```

```sh
$B/explorer masters --db /data/hdd/masters/db/2026-11 \
    --bind 127.0.0.1:9003 --admin-bind 127.0.0.1:9103 \
    --cors \
    --cache 4g \
    --blocking-threads 12
```

```sh
$B/explorer broadcasts --db /data/hdd/broadcasts/db/2026-11 \
    --bind 127.0.0.1:9005 --admin-bind 127.0.0.1:9105 \
    --cors \
    --cache 1g
```

```sh
$B/explorer player --db /data/ssd/player/db \
    --bind 127.0.0.1:9004 --admin-bind 127.0.0.1:9104 \
    --cors \
    --db-path /data/ssd/player/sst:250g --db-path /data/hdd/player/sst:4t \
    --cache 4g \
    --lila-bearer-file /etc/explorer-bearer
```

Important options:

* `--cache`: Block caches total only 24 GiB, so that most RAM is page cache.
  As long as meta data is cached, the page cache (compressed blocks) saves
  about as many disk reads per GiB as the block cache, survives restarts,
  and leaves room for a second lichess instance during the monthly switch.
  No `--direct-reads` to use page cache.
* `--pin-metadata`: Loads and pins all index and filter blocks at startup
  (~1 min on the HDDs, 10.2 GiB as of 2026-11, growing with the number of
  games), so that a lookup needs at most one data block read. +30%
  throughput from a cold start. `--cache` must exceed the metadata with
  some room for data blocks.
* `--parallel-fetch`: Reads the games of a response concurrently. Useful for
  improved I/O scheduling on HDD.
* `--blocking-threads`: It can be useful to oversubscribe as configured here.
* `--response-cache`: The default of 100000 had a 28% hit rate in 2026-11.
  More gains little.
* `--no-blacklist` / `--lila-bearer-file`: The official Lichess instance
  gets to use a blacklist with players marked by moderators and relaxed
  internal rate limits for personal explorer indexing.
* `--admin-bind`: Prometheus metrics at `/metrics` (and
  `DELETE /player/{id}` for the personal explorer). Keep private.

Specific to the personal explorer:

* `--db-path`: Here used multiple times, so that new data goes to NVMe,
  moving the last level to HDD if needed.
  The write ahead log stays on NVMe in `--db`.
  The sizes are not hard limits, and level 0, compaction backlog,
  and large rebuilds may cause them to be exceeded by a few GiB.
* `--rate-limit`: Defaults to 16 MiB/s, so player database compactions do not
  disturb the other servers too much.

### Testing

Replay an nginx request log (tab separated `$msec`, `$status`,
`$request_time`, `$upstream_response_time`, `$request_uri`) against the
servers:

```sh
$B/stress_explorer samples/requests/explorer-2026-11-06T1520Z-1h.tsv.zst \
    --lichess-url http://127.0.0.1:9002 \
    --masters-url http://127.0.0.1:9003 \
    --player-url http://127.0.0.1:9004
```

## Indexing

### What to expect?

Indexing run of ~2.4 TiB input PGNs

| Step | Time | Peak RSS |
| --- | --- | --- |
| `pgn_to_parquet` | 2 h 08 min | 28 GiB |
| `parquet_to_positions` (3 passes, `--scratch-budget 2863g`) | 2 h 40 min | 80 GiB |
| `parquet_to_games` | 15 min | 2 GiB |
| `ingest` | 8 s | |

on this development hardware:

* AMD Ryzen 9 9950X (16 cores, 32 threads), `--threads 30`
* 192 GiB RAM, `--memory-budget 100g`
* Input PGNs on HDD readable at ~330 MiB/s sequential
* Output and scratch space on 7.3 TiB NVMe, sustaining ~2.6 GiB/s reads +
  2.7 GiB/s writes concurrently.

### `pgn_to_parquet`

Prepare a parquet file from PGNs for further processing.

**Input:** ~2.4 TiB of monthly game dumps from https://database.lichess.org \
**Output:** ~470 GiB parquet file \
**Typical bottleneck:** sequential reads of the dumps (from HDDs) > CPU

Inputs must be in chronological order by month.

Example:

```sh
pgns=$(ls samples/lichess_db/*/lichess_db_*_rated_*.pgn.zst | awk -F_ '{print $NF, $0}' | sort -s -k1,1 | cut -d' ' -f2)
$B/pgn_to_parquet --out lichess/lichess_db_rated.parquet $pgns
```

### `parquet_to_positions`

Scan out position SSTs from the parquet file.

**Input:** ~470 GiB parquet file from above \
**Output:** ~2 TiB of SST files \
**Additional resources:** ideally ~5.5 TiB fast disk scratch space (for a
single pass, ~3 TiB for 2 passes, ~1.8 TiB for 3), ~100 GiB RAM \
**Typical bottleneck:** CPU, because every pass replays all games (~50 min per
pass on the development hardware), scratch space determining the number of
passes > scratch write throughput (a single pass writes ~5 TiB) > memory

Walk the parquet file to produce SSTs indexed by position. Can walk the
parquet multiple times to make do with insufficient scratch space.

Scratch space on hard disks works, but then the run is bound by sequential
disk throughput: all scratch data is written once and read once, however many
passes there are. Scratch and SST files are written through the page cache,
so that kernel writeback keeps the many concurrently written files
sequential.

Example:

```sh
$B/parquet_to_positions lichess/lichess_db_rated.parquet --out lichess/sst --scratch scratch --scratch-budget 6000g --memory-budget 100g
```

### `parquet_to_games`

Scan out game SSTs

**Input:** ~470 GiB parquet file from above \
**Output:** ~560 GiB of SST files \
**Additional resources:** no scratch space, ~2 GiB RAM \
**Typical bottleneck:** CPU (compression)

```sh
$B/parquet_to_games lichess/lichess_db_rated.parquet --out lichess/sst/games
```

### Broadcasts

The monthly broadcast dumps (~1.3 M games, ~710 MiB) have their own
conversion to parquet, after which they are indexed like the lichess games
(about a minute in total):

```sh
$B/broadcasts_to_parquet /mnt/lichess_db/broadcasts --out broadcasts/broadcasts.parquet
$B/parquet_to_positions broadcasts/broadcasts.parquet --out broadcasts/sst --scratch scratch --scratch-budget 50g --memory-budget 32g
$B/parquet_to_games broadcasts/broadcasts.parquet --out broadcasts/sst/games
```

The tags of broadcasts are typed by many organizers and relay tools, so
`broadcasts_to_parquet` is lenient: dates come from `Date`, else `UTCDate`,
else the month of the dump; speeds from the free-form `TimeControl`, where
it can be made out; ratings and titles from the tags (mostly FIDE ratings).
Games without a result or with fewer than 2 plies are skipped, games repeated
in several broadcasts are kept once, and moves after an illegal move (often
glitches of electronic boards) are dropped.

Broadcast games have no Lichess ids. Each game gets its parquet row as id,
which is also its `GameIndex`, so `/broadcasts/pgn/<game_id>` needs no
`game_ids` mapping. The ids change when the database is rebuilt: the stable
reference is `gameUrl`.

## Database design

The main design decision in v4 is to **prioritize (offline) indexing
performance**. It seems irrelevant for users, and indeed until now we were
satisfied with indexing games ~2x faster than they were being played.
But it allows iterating and actually testing new ideas, leading to overall
better performance after all.

### Read-only masters and lichess dbs

**`games`**: Game meta data and `PackedMoves`, indexing by internal
`GameIndex`.

**`game_ids`**: Mapping Lichess `GameId` to internal `GameIndex`. Only used
for the `/masters/pgn/<game_id>` endpoint.

**`positions`**: Denormalized statistics for positions (in groups by month,
move, rating and speed, which can be summed for the respective filter). Indexed
by 96-bit `PositionKey` (based on Zobrist hashing). Positions that have been
reached only once are not stored and go to `cold_positions` instead.

**`cold_positions`**: The long tail of positions that have been reached only
once. Indexed by a truncated hash, and merely pointing to the games in which
they *may* have been reached. At runtime, the candidate games are loaded
to provide the meta data, and replayed to check if any position actually
matches.

This warm/cold split is tricky to efficiently maintain in a live database,
but trivial when creating a read-only database offline. It saves so much space,
that 2 instances can live side by side for a blue/green rollover, so having
only offline indexing is fine.

### Live-indexed player db

However the player db needs online indexing. It uses the same design with
these changes:

* `positions` and `cold_positions` keys are prefixed with an internal player id
  and a generation number. We can do indexing into the next generation and
  drop the previous one, basically like the blue/green rollover of the lichess
  database.
* To allow *some* live indexing, we add associative merge operators
  for `positions` and `cold_positions`, and relax the requirement for the
  hard split at exactly one game. Instead, a read always hits both and merges
  the result. The generation rollover above serves as a periodic compaction
  step.

## License

Licensed under the GNU Affero General Public License v3. See the `LICENSE` file
for details.
