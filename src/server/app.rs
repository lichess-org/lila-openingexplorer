use std::{
    net::SocketAddr,
    ops::Deref,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use moka::future::Cache;
use partial_sort::PartialSort;
use rocksdb::DBPinnableSlice;
use shakmaty::{EnPassantMode, fen::Fen, san::SanPlus, variant::VariantPosition};
use tokio::{runtime::Handle, sync::Semaphore, task};

use crate::{
    packed::{
        CellKey, GameId, GameIndex, GroupHeader, InvalidGameId, LichessEntry, PositionKey, Rating,
        RatingGroup, unpack_game_value,
    },
    server::{
        blacklist::{self, Blacklist, LilaConfig},
        db::Database,
        explore::{
            GameRef, MASTERS_TOP_CANDIDATES, MAX_MASTERS_GAMES, PreparedMove, prepare_lichess,
            prepare_masters,
        },
        listen,
        metrics::Metrics,
        openings::{self, Openings},
        pgn::masters_pgn,
        query::{
            BroadcastsPlayer, BroadcastsPlayerParam, LichessQuery, MastersQuery, Play, PlayError,
            PlayPosition, Source, SourceParam, source,
        },
        replay::find_visit,
        response::{
            ExplorerGame, ExplorerGameWithUci, ExplorerMove, ExplorerResponse, HistoryEntry, Stats,
        },
    },
    util::{Counter, Exposition},
};

/// Which database the server serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Lichess,
    Masters,
    Broadcasts,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Lichess => "lichess",
            Kind::Masters => "masters",
            Kind::Broadcasts => "broadcasts",
        }
    }
}

/// A query of either database, as the key of the response cache.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ExploreQuery {
    Lichess(LichessQuery),
    Masters(MastersQuery),
    Broadcasts(LichessQuery, Option<BroadcastsPlayer>),
}

impl ExploreQuery {
    fn play(&self) -> &Play {
        match self {
            ExploreQuery::Lichess(query) | ExploreQuery::Broadcasts(query, _) => &query.play,
            ExploreQuery::Masters(query) => &query.play,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub kind: Kind,
    pub bind: SocketAddr,
    pub admin_bind: Option<SocketAddr>,
    pub cors: bool,
    pub cache_entries: u64,
    pub cache_ttl: Duration,
    pub blocking_threads: usize,
    pub parallel_fetch: bool,
    pub cold: bool,
    /// TSV files with the opening names to start with.
    pub openings: Vec<PathBuf>,
    /// Time between downloads of the opening names, or zero for never.
    pub openings_refresh: Duration,
    /// Lichess only: files with the blacklisted users to start with.
    pub blacklist_files: Vec<PathBuf>,
    /// Lichess only: where to update the blacklist from, if at all.
    pub blacklist: Option<LilaConfig>,
}

impl AppConfig {
    fn max_age(&self) -> Duration {
        let mut max_age = Duration::from_secs(60 * 60 * 24);
        if !self.openings_refresh.is_zero() {
            max_age = max_age.min(self.openings_refresh);
        }
        if let Some(blacklist) = &self.blacklist {
            max_age = max_age.min(blacklist.refresh);
        }
        max_age
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("bad request: {0}")]
    Query(#[from] QueryRejection),
    #[error("bad request: {0}")]
    Play(#[from] PlayError),
    #[error("bad request: {0}")]
    GameId(#[from] InvalidGameId),
    #[error("not found")]
    NotFound,
    #[error("database: {0}")]
    Db(#[from] rocksdb::Error),
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Error::Query(_) | Error::Play(_) | Error::GameId(_) => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            Error::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            Error::Db(_) => {
                log::error!("{self}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error".to_owned(),
                )
            }
        }
        .into_response()
    }
}

pub struct AppState {
    config: AppConfig,
    db: Arc<Database>,
    openings: RwLock<Openings>,
    blacklist: Blacklist,
    cache: Cache<ExploreQuery, Bytes>,
    cache_control: HeaderValue, // For successful explorer responses
    semaphore: Semaphore,
    metrics: Metrics,
}

type Shared = Arc<AppState>;

impl AppState {
    /// The packed entry of a position, in all games or in the games of a
    /// player: from the positions column family, or (unless disabled)
    /// synthesized from the single game that reached it.
    fn entry(
        &self,
        pos: &VariantPosition,
        player: Option<BroadcastsPlayer>,
    ) -> Result<Option<Entry<'_>>, rocksdb::Error> {
        let hash = PositionKey::new(pos);
        let key = match player {
            Some(player) => hash.with_player(player.fide_id, player.color),
            None => hash,
        };
        if let Some(entry) = self.db.positions_entry(&key)? {
            self.metrics.positions_hits.inc();
            return Ok(Some(Entry::Pinned(entry)));
        }
        if !self.config.cold {
            self.metrics.misses.inc();
            return Ok(None);
        }
        let candidates = self.db.cold_candidates(&key)?;
        if candidates.is_empty() {
            self.metrics.misses.inc();
            return Ok(None);
        }
        let mut entry = LichessEntry::new();
        let mut found = false;
        for (id, game) in candidates
            .iter()
            .zip(self.load_games(&candidates, &self.metrics.cold_games_loaded)?)
        {
            let Some(game) = game else {
                log::warn!("cold candidate {id} not found in games");
                continue;
            };
            let (_, game) = unpack_game_value(&game);
            if player.is_some_and(|player| game.fide_ids()[player.color] != Some(player.fide_id)) {
                continue;
            }
            let visit = match find_visit(&game, &hash) {
                Ok(visit) => visit,
                Err(err) => {
                    log::error!("dropping cold candidate {id}: {err}");
                    continue;
                }
            };
            if let Some(visit) = visit {
                // As recorded by parquet_to_positions.
                let ratings = game.ratings_or_default();
                let (rating_group, rating) = match player {
                    Some(player) => {
                        let opponent = ratings[!player.color];
                        (RatingGroup::select(opponent), opponent)
                    }
                    None => (game.rating_group(), ratings[visit.turn]),
                };
                entry.add_game(
                    CellKey::new(
                        visit.m,
                        GroupHeader {
                            speed: game.speed,
                            rating_group,
                        },
                        game.date.earliest_month(),
                    ),
                    rating,
                    game.outcome,
                    *id,
                );
                found = true;
            }
        }
        if found {
            self.metrics.cold_hits.inc();
            let mut buf = Vec::new();
            entry.pack_entire(&mut buf);
            Ok(Some(Entry::Owned(buf)))
        } else {
            self.metrics.misses.inc();
            Ok(None)
        }
    }

    /// Loads games by id, keeping the order.
    fn load_games(
        &self,
        ids: &[GameIndex],
        loaded: &Counter,
    ) -> Result<Vec<Option<Vec<u8>>>, rocksdb::Error> {
        loaded.add(ids.len() as u64);
        if !self.config.parallel_fetch {
            return Ok(self
                .db
                .games(ids)?
                .into_iter()
                .map(|game| game.map(|game| game.to_vec()))
                .collect());
        }
        let mut games = Vec::with_capacity(ids.len());
        let mut missing = Vec::new();
        for (i, cached) in self.db.cached_games(ids)?.into_iter().enumerate() {
            match cached {
                Some(game) => games.push(game.map(|game| game.to_vec())),
                None => {
                    games.push(None);
                    missing.push(i);
                }
            }
        }
        self.metrics.parallel_fetch_games.add(missing.len() as u64);
        match missing[..] {
            [] => (),
            [i] => games[i] = self.db.game(ids[i])?.map(|game| game.to_vec()),
            _ => {
                // Called on a thread of the blocking pool (outside of async
                // contexts), so it can wait for the fetches, which run on
                // further threads of the same pool.
                let runtime = Handle::current();
                let fetches: Vec<_> = missing
                    .iter()
                    .map(|&i| {
                        let db = Arc::clone(&self.db);
                        let id = ids[i];
                        let fetch = runtime.spawn_blocking(move || {
                            db.game(id).map(|game| game.map(|game| game.to_vec()))
                        });
                        (i, fetch)
                    })
                    .collect();
                runtime.block_on(async {
                    for (i, fetch) in fetches {
                        games[i] = fetch.await.expect("game fetch")?;
                    }
                    Ok::<_, rocksdb::Error>(())
                })?;
            }
        }
        Ok(games)
    }

    /// Drops the games of blacklisted players, as if they were not found.
    fn hide_blacklisted(&self, games: &mut [Option<Vec<u8>>]) {
        if self.blacklist.is_empty() {
            return;
        }
        for slot in games {
            if let Some(game) = slot {
                let (_, game) = unpack_game_value(game);
                if self
                    .blacklist
                    .contains_any([game.players.white.name, game.players.black.name])
                {
                    self.metrics.blacklisted_games.inc();
                    *slot = None;
                }
            }
        }
    }

    /// Moves of a response, with the average rating of the movers, or in
    /// the games of a player, the average rating of the opponents and the
    /// performance of the player.
    fn explorer_moves(
        &self,
        pos: &VariantPosition,
        moves: Vec<PreparedMove>,
        player: Option<BroadcastsPlayer>,
        games: &mut Vec<GameIndex>,
    ) -> Vec<(ExplorerMove, Option<usize>)> {
        let openings = self.openings.read().expect("read openings");
        moves
            .into_iter()
            .filter_map(|pm| {
                let uci = pm.m.unpack();
                let Ok(m) = uci.to_move(pos) else {
                    // Only possible if the key of the position collides
                    // with the key of another position.
                    log::warn!(
                        "skipping illegal move {uci} in {}",
                        Fen::from_position(pos, EnPassantMode::Legal)
                    );
                    return None;
                };
                let mut pos_after = pos.clone();
                let san = SanPlus::from_move_and_play_unchecked(&mut pos_after, m);
                let game = pm.game.map(|id| {
                    games.push(id);
                    games.len() - 1
                });
                Some((
                    ExplorerMove {
                        uci,
                        san,
                        average_rating: match player {
                            Some(_) => None,
                            None => pm.stats.average_rating(),
                        },
                        average_opponent_rating: match player {
                            Some(_) => pm.stats.average_rating(),
                            None => None,
                        },
                        performance: player.and_then(|player| pm.stats.performance(player.color)),
                        stats: Stats::from(&pm.stats),
                        game: None,
                        opening: openings.classify_exact(&pos_after).cloned(),
                    },
                    game,
                ))
            })
            .collect()
    }

    fn with_uci(
        refs: &[GameRef],
        games: &[Option<Vec<u8>>],
        offset: usize,
        kind: Kind,
    ) -> Vec<ExplorerGameWithUci> {
        refs.iter()
            .zip(&games[offset..])
            .filter_map(|(game_ref, game)| {
                game.as_ref().map(|game| {
                    let (id, game) = unpack_game_value(game);
                    ExplorerGameWithUci {
                        uci: game_ref.m.unpack(),
                        game: ExplorerGame::new(id, &game, kind),
                    }
                })
            })
            .collect()
    }

    /// A lichess or broadcasts response.
    fn lichess(
        &self,
        query: &LichessQuery,
        player: Option<BroadcastsPlayer>,
        play: PlayPosition,
        kind: Kind,
    ) -> Result<Bytes, rocksdb::Error> {
        let PlayPosition { pos, opening } = play;
        let entry = self.entry(&pos, player)?;
        let bytes: &[u8] = entry.as_deref().unwrap_or(&[]);
        let prepared = prepare_lichess(bytes, &query.filter, &query.limits, query.history);

        let mut ids = Vec::new();
        let mut moves = self.explorer_moves(&pos, prepared.moves, player, &mut ids);
        let recent_offset = ids.len();
        ids.extend(prepared.recent_games.iter().map(|g| g.id));
        let top_offset = ids.len();
        ids.extend(prepared.top_games.iter().map(|g| g.id));
        let mut games = self.load_games(&ids, &self.metrics.response_games_loaded)?;
        self.hide_blacklisted(&mut games);
        attach_single_games(&mut moves, &games, kind);

        let response = ExplorerResponse {
            total: Stats::from(&prepared.total),
            moves: moves.into_iter().map(|(m, _)| m).collect(),
            recent_games: Some(Self::with_uci(
                &prepared.recent_games,
                &games,
                recent_offset,
                kind,
            )),
            top_games: Some(Self::with_uci(
                &prepared.top_games,
                &games,
                top_offset,
                kind,
            )),
            opening,
            history: prepared.history.map(|history| {
                history
                    .into_iter()
                    .map(|segment| HistoryEntry {
                        month: segment.month,
                        stats: Stats::from(&segment.stats),
                    })
                    .collect()
            }),
            queue_position: None,
        };
        Ok(Bytes::from(
            serde_json::to_vec(&response).expect("serialize"),
        ))
    }

    fn masters(&self, query: &MastersQuery, play: PlayPosition) -> Result<Bytes, rocksdb::Error> {
        let PlayPosition { pos, opening } = play;
        let entry = self.entry(&pos, None)?;
        let bytes: &[u8] = entry.as_deref().unwrap_or(&[]);
        let prepared = prepare_masters(
            bytes,
            &query.filter(),
            &query.limits,
            MASTERS_TOP_CANDIDATES,
        );

        let mut ids = Vec::new();
        let mut moves = self.explorer_moves(&pos, prepared.moves, None, &mut ids);
        let candidates_offset = ids.len();
        ids.extend(prepared.candidates.iter().map(|g| g.id));
        let games = self.load_games(&ids, &self.metrics.response_games_loaded)?;
        attach_single_games(&mut moves, &games, Kind::Masters);

        // Rank the candidates by their actual ratings.
        let mut top_games: Vec<(i32, usize)> = prepared
            .candidates
            .iter()
            .zip(&games[candidates_offset..])
            .enumerate()
            .filter_map(|(i, (_, game))| {
                game.as_ref().map(|game| {
                    let (_, game) = unpack_game_value(game);
                    let rating = |rating: Option<Rating>| rating.map_or(0, i32::from);
                    (
                        rating(game.players.white.rating) + rating(game.players.black.rating),
                        i,
                    )
                })
            })
            .collect();
        let num = query
            .limits
            .top_games
            .min(MAX_MASTERS_GAMES)
            .min(top_games.len());
        top_games.partial_sort(num, |(a, _), (b, _)| b.cmp(a));
        top_games.truncate(num);
        let top_games = top_games
            .into_iter()
            .map(|(_, i)| {
                let game_ref = &prepared.candidates[i];
                let (id, game) =
                    unpack_game_value(games[candidates_offset + i].as_deref().expect("loaded"));
                ExplorerGameWithUci {
                    uci: game_ref.m.unpack(),
                    game: ExplorerGame::new(id, &game, Kind::Masters),
                }
            })
            .collect();

        let response = ExplorerResponse {
            total: Stats::from(&prepared.total),
            moves: moves.into_iter().map(|(m, _)| m).collect(),
            recent_games: None,
            top_games: Some(top_games),
            opening,
            history: None,
            queue_position: None,
        };
        Ok(Bytes::from(
            serde_json::to_vec(&response).expect("serialize"),
        ))
    }

    fn explore(&self, query: &ExploreQuery, play: PlayPosition) -> Result<Bytes, rocksdb::Error> {
        match query {
            ExploreQuery::Lichess(query) => self.lichess(query, None, play, Kind::Lichess),
            ExploreQuery::Masters(query) => self.masters(query, play),
            ExploreQuery::Broadcasts(query, player) => {
                self.lichess(query, *player, play, Kind::Broadcasts)
            }
        }
    }

    fn pgn(&self, id: GameId) -> Result<String, Error> {
        self.metrics.pgn_requests.inc();
        let index = self.db.game_index(id)?.ok_or(Error::NotFound)?;
        let game = self.db.game(index)?.ok_or(Error::NotFound)?;
        let (id, game) = unpack_game_value(&game);
        masters_pgn(id, &game).map_err(|err| {
            log::error!("not serving pgn of {id}: {err}");
            Error::NotFound
        })
    }
}

/// A packed entry, borrowed from the block cache or synthesized.
enum Entry<'a> {
    Pinned(DBPinnableSlice<'a>),
    Owned(Vec<u8>),
}

impl Deref for Entry<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Entry::Pinned(slice) => slice,
            Entry::Owned(vec) => vec,
        }
    }
}

/// Attaches the only game of each move, once the games are loaded.
fn attach_single_games(
    moves: &mut [(ExplorerMove, Option<usize>)],
    games: &[Option<Vec<u8>>],
    kind: Kind,
) {
    for (m, index) in moves {
        if let Some(i) = *index
            && let Some(game) = &games[i]
        {
            let (id, game) = unpack_game_value(game);
            m.game = Some(ExplorerGame::new(id, &game, kind));
        }
    }
}

async fn blocking<T: Send + 'static>(
    state: &Shared,
    f: impl FnOnce(&Shared) -> T + Send + 'static,
) -> T {
    let _permit = state
        .semaphore
        .acquire()
        .await
        .expect("semaphore not closed");
    let state = Arc::clone(state);
    task::spawn_blocking(move || f(&state))
        .await
        .expect("blocking task")
}

/// Maps a rejected query string to a bad request.
fn parse_query<T>(state: &AppState, query: Result<Query<T>, QueryRejection>) -> Result<T, Error> {
    query.map(|Query(query)| query).map_err(|err| {
        state.metrics.bad_requests.inc();
        Error::from(err)
    })
}

async fn lichess(
    State(state): State<Shared>,
    query: Result<Query<LichessQuery>, QueryRejection>,
    source_param: Result<Query<SourceParam>, QueryRejection>,
) -> Result<Response, Error> {
    let query = parse_query(&state, query)?;
    explore(state, ExploreQuery::Lichess(query), source(source_param)).await
}

async fn broadcasts(
    State(state): State<Shared>,
    query: Result<Query<LichessQuery>, QueryRejection>,
    player: Result<Query<BroadcastsPlayerParam>, QueryRejection>,
    source_param: Result<Query<SourceParam>, QueryRejection>,
) -> Result<Response, Error> {
    let query = parse_query(&state, query)?;
    let BroadcastsPlayerParam(player) = parse_query(&state, player)?;
    explore(
        state,
        ExploreQuery::Broadcasts(query, player),
        source(source_param),
    )
    .await
}

async fn masters(
    State(state): State<Shared>,
    query: Result<Query<MastersQuery>, QueryRejection>,
    source_param: Result<Query<SourceParam>, QueryRejection>,
) -> Result<Response, Error> {
    let query = parse_query(&state, query)?;
    explore(state, ExploreQuery::Masters(query), source(source_param)).await
}

async fn explore(
    state: Shared,
    query: ExploreQuery,
    source: Option<Source>,
) -> Result<Response, Error> {
    let started = Instant::now();
    let play = query
        .play()
        .position(&state.openings.read().expect("read openings"))
        .inspect_err(|_| state.metrics.bad_requests.inc())?;
    state.metrics.requests.inc();
    state.metrics.sources.inc(source);
    let state2 = Arc::clone(&state);
    let entry = state
        .cache
        .entry(query.clone())
        .or_try_insert_with(async move {
            state2.metrics.computed.inc();
            blocking(&state2, move |state| {
                let started = Instant::now();
                let bytes = state.explore(&query, play);
                state.metrics.compute.record(started.elapsed());
                bytes
            })
            .await
        })
        .await
        .map_err(|err| Error::Db((*err).clone()))?;
    let histogram = if entry.is_fresh() {
        &state.metrics.request_computed
    } else {
        &state.metrics.request_not_computed
    };
    histogram.record(started.elapsed());
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, state.cache_control.clone())
        .body(Body::from(entry.into_value()))
        .expect("response"))
}

async fn masters_pgn_handler(
    State(state): State<Shared>,
    Path(id): Path<String>,
) -> Result<Response, Error> {
    let id: GameId = id.parse()?;
    let pgn = blocking(&state, move |state| state.pgn(id)).await?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-chess-pgn")
        .header(header::CACHE_CONTROL, "public, max-age=2592000") // 30d
        .body(Body::from(pgn))
        .expect("response"))
}

async fn metrics(State(state): State<Shared>) -> Response {
    let mut out = Exposition::new();
    state.metrics.write(state.config.kind, &mut out);
    out.gauge(
        "response_cache_entries",
        "Entries in the response cache.",
        state.cache.entry_count(),
    );
    out.gauge(
        "block_cache_usage_bytes",
        "Memory used by the RocksDB block cache.",
        state.db.cache_usage(),
    );
    out.gauge(
        "block_cache_pinned_usage_bytes",
        "Memory used by pinned entries of the RocksDB block cache.",
        state.db.cache_pinned_usage(),
    );
    out.gauge(
        "openings",
        "Known opening names.",
        state.openings.read().expect("read openings").len(),
    );
    if state.config.kind == Kind::Lichess {
        out.gauge(
            "blacklisted_players",
            "Players on the blacklist.",
            state.blacklist.len(),
        );
    }
    write_tickers(&state.db, &mut out);
    listen::metrics_response(out)
}

/// RocksDB statistics, if collected (not --no-db-statistics).
fn write_tickers(db: &Database, out: &mut Exposition) {
    use rocksdb::statistics::Ticker;
    if let Some(hits) = db.ticker(Ticker::BlockCacheHit) {
        out.counter(
            "rocksdb_block_cache_hits_total",
            "RocksDB block cache hits.",
            hits,
        );
    }
    out.labeled_counter(
        "rocksdb_block_cache_misses_total",
        "RocksDB block cache misses, by block type.",
        "block",
        [
            ("index", Ticker::BlockCacheIndexMiss),
            ("filter", Ticker::BlockCacheFilterMiss),
            ("data", Ticker::BlockCacheDataMiss),
        ]
        .into_iter()
        .filter_map(|(block, ticker)| Some((block, db.ticker(ticker)?))),
    );
    if let Some(useful) = db.ticker(Ticker::BloomFilterUseful) {
        out.counter(
            "rocksdb_bloom_filter_useful_total",
            "Point lookups that a filter ruled out.",
            useful,
        );
    }
}

async fn db_prop(State(state): State<Shared>, Path(prop): Path<String>) -> Result<String, Error> {
    blocking(&state, move |state| {
        state.db.property(&prop)?.ok_or(Error::NotFound)
    })
    .await
}

async fn cf_prop(
    State(state): State<Shared>,
    Path((cf, prop)): Path<(String, String)>,
) -> Result<String, Error> {
    blocking(&state, move |state| {
        state.db.cf_property(&cf, &prop)?.ok_or(Error::NotFound)
    })
    .await
}

pub async fn serve(config: AppConfig, db: Database) -> Result<(), Box<dyn std::error::Error>> {
    let openings = Openings::load_files(&config.openings)?;
    let blacklist = Blacklist::load_files(&config.blacklist_files)?;

    let state: Shared = Arc::new(AppState {
        cache: Cache::builder()
            .max_capacity(config.cache_entries)
            .time_to_live(config.cache_ttl)
            .build(),
        cache_control: HeaderValue::try_from(format!(
            "public, max-age={}",
            config.max_age().as_secs()
        ))
        .expect("cache control"),
        semaphore: Semaphore::new(config.blocking_threads),
        openings: RwLock::new(openings),
        blacklist,
        metrics: Metrics::default(),
        config,
        db: Arc::new(db),
    });

    if !state.config.openings_refresh.is_zero() {
        let state = Arc::clone(&state);
        task::spawn(async move {
            openings::periodic_refresh(&state.openings, state.config.openings_refresh, || {
                state.cache.invalidate_all()
            })
            .await;
        });
    }

    if let Some(lila) = state.config.blacklist.clone() {
        let state = Arc::clone(&state);
        task::spawn(async move {
            blacklist::periodic_update(&state.blacklist, lila, || state.cache.invalidate_all())
                .await
        });
    }

    let app = Router::new();
    let app = match state.config.kind {
        Kind::Lichess => app.route("/lichess", get(lichess)),
        Kind::Masters => app
            .route("/masters", get(masters))
            .route("/masters/pgn/{id}", get(masters_pgn_handler)),
        Kind::Broadcasts => app.route("/broadcasts", get(broadcasts)),
    };
    let app = app.with_state(Arc::clone(&state));
    let app = if state.config.cors {
        app.layer(listen::cors())
    } else {
        app
    };

    let admin = state.config.admin_bind.map(|addr| {
        let router = Router::new()
            .route("/metrics", get(metrics))
            .route("/db/{prop}", get(db_prop))
            .route("/cf/{cf}/{prop}", get(cf_prop))
            .with_state(Arc::clone(&state));
        (addr, router)
    });

    listen::serve_until_signal(state.config.bind, app, admin).await?;
    Ok(())
}
