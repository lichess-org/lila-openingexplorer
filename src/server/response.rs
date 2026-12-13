use serde::Serialize;
use serde_with::{DisplayFromStr, TryFromInto, serde_as};
use shakmaty::{ByColor, Color, san::SanPlus, uci::UciMove};

use crate::{
    packed::{
        BorrowedEventInfo, BorrowedGamePlayer, BorrowedLichessGame, FideId, GameId, Month, Rating,
        RatingMode, Speed, SubStats,
    },
    server::{app::Kind, openings::Opening},
};

/// Event tags of masters and broadcast games (the url of a broadcast game is
/// [`ExplorerGame::url`]).
#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerEvent {
    pub event: Option<String>,
    pub site: Option<String>,
    pub round: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broadcast_name: Option<String>,
}

impl From<BorrowedEventInfo<'_>> for ExplorerEvent {
    fn from(event: BorrowedEventInfo<'_>) -> ExplorerEvent {
        ExplorerEvent {
            event: event.event.map(str::to_owned),
            site: event.site.map(str::to_owned),
            round: event.round.map(str::to_owned),
            broadcast_name: event.broadcast_name.map(str::to_owned),
        }
    }
}

#[serde_as]
#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerGamePlayer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fide_id: Option<FideId>,
    #[serde_as(as = "Option<TryFromInto<i32>>")]
    pub rating: Option<Rating>,
}

impl ExplorerGamePlayer {
    fn new(player: BorrowedGamePlayer<'_>, fide_id: Option<FideId>) -> ExplorerGamePlayer {
        ExplorerGamePlayer {
            title: player.title.map(str::to_owned),
            name: player.name.to_owned(),
            fide_id,
            rating: player.rating,
        }
    }
}

#[serde_as]
#[derive(Serialize, Debug, Clone)]
pub struct ExplorerGame {
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<GameId>,
    pub url: String,
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub winner: Option<Color>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<Speed>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<RatingMode>,
    pub black: ExplorerGamePlayer,
    pub white: ExplorerGamePlayer,
    pub year: u32,
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub month: Option<Month>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub event: Option<ExplorerEvent>,
}

impl ExplorerGame {
    pub fn new(id: GameId, game: &BorrowedLichessGame<'_>, kind: Kind) -> ExplorerGame {
        let (id, url) = match kind {
            Kind::Lichess => (Some(id), format!("/game/{id}")),
            Kind::Masters => (Some(id), format!("/import/master/{id}/white")),
            Kind::Broadcasts => (
                None,
                game.event
                    .and_then(|event| event.game_url)
                    .unwrap_or_default()
                    .to_owned(),
            ),
        };
        let fide_ids = match kind {
            Kind::Broadcasts => game.event.map(|event| event.fide_ids).unwrap_or_default(),
            Kind::Lichess | Kind::Masters => ByColor::default(),
        };
        ExplorerGame {
            id,
            url,
            winner: game.outcome.winner(),
            speed: match kind {
                Kind::Masters => None,
                Kind::Lichess | Kind::Broadcasts => game.speed,
            },
            mode: (kind == Kind::Lichess).then_some(game.rating_mode),
            black: ExplorerGamePlayer::new(game.players.black, fide_ids.black),
            white: ExplorerGamePlayer::new(game.players.white, fide_ids.white),
            year: game.date.year(),
            month: match kind {
                // Lichess games always have a month.
                Kind::Lichess => Some(game.date.earliest_month()),
                Kind::Masters | Kind::Broadcasts => game
                    .date
                    .month()
                    .map(|m| Month::from_year_and_month(game.date.year() as u16, u16::from(m)))
                    .and_then(Result::ok),
            },
            event: match kind {
                Kind::Lichess => None,
                Kind::Masters | Kind::Broadcasts => game.event.map(ExplorerEvent::from),
            },
        }
    }
}

#[serde_as]
#[derive(Serialize, Debug, Clone)]
pub struct ExplorerGameWithUci {
    #[serde_as(as = "DisplayFromStr")]
    pub uci: UciMove,
    #[serde(flatten)]
    pub game: ExplorerGame,
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct Stats {
    pub white: u64,
    pub draws: u64,
    pub black: u64,
}

impl From<&SubStats> for Stats {
    fn from(stats: &SubStats) -> Stats {
        Stats {
            white: stats.white,
            draws: stats.draws,
            black: stats.black,
        }
    }
}

#[serde_as]
#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerMove {
    #[serde_as(as = "DisplayFromStr")]
    pub uci: UciMove,
    #[serde_as(as = "DisplayFromStr")]
    pub san: SanPlus,
    #[serde_as(as = "Option<TryFromInto<i32>>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_rating: Option<Rating>,
    #[serde_as(as = "Option<TryFromInto<i32>>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_opponent_rating: Option<Rating>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance: Option<i32>,
    #[serde(flatten)]
    pub stats: Stats,
    pub game: Option<ExplorerGame>,
    pub opening: Option<Opening>,
}

#[serde_as]
#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    #[serde_as(as = "DisplayFromStr")]
    pub month: Month,
    #[serde(flatten)]
    pub stats: Stats,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerResponse {
    #[serde(flatten)]
    pub total: Stats,
    pub moves: Vec<ExplorerMove>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_games: Option<Vec<ExplorerGameWithUci>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_games: Option<Vec<ExplorerGameWithUci>>,
    pub opening: Option<Opening>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<HistoryEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<u64>,
}

impl ExplorerResponse {
    pub fn total_games(&self) -> u64 {
        self.total.white + self.total.draws + self.total.black
    }
}
