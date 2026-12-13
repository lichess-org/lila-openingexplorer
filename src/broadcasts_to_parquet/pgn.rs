use std::{io, ops::ControlFlow};

use pgn_reader::{RawComment, RawTag, Skip, Visitor};
use shakmaty::{
    ByColor, CastlingMode, KnownOutcome, Outcome, Position,
    fen::Fen,
    san::{San, SanPlus},
    variant::{Variant, VariantPosition},
};

use crate::{
    broadcasts_to_parquet::time_control::{
        CLOCK_PLIES, TimeControlSpeed, clock, speed_from_clocks, speed_from_time_control,
    },
    lila_variant::LilaVariant,
    packed::{
        EventInfo, FideId, GamePlayer, LaxDate, LichessGame, Month, PackedMoves, Rating,
        RatingMode, pack_setup,
    },
};

/// Titles that are kept (others, like `-` or `k`, are dropped). Games of
/// `BOT` players are skipped altogether (see [`ParsedBroadcastGame::is_engine_game`]).
const TITLES: [&str; 11] = [
    "GM", "IM", "FM", "CM", "NM", "WGM", "WIM", "WFM", "WCM", "WNM", "LM",
];

/// Since this dump, players with a FIDE id have a `WhiteFideId` or
/// `BlackFideId` tag. Ratings of other players are often entered by hand or
/// come from national lists, so they are dropped.
/// Well-known engines, by a word of their name, for games between two of
/// them. Engines whose names are also surnames of human players (like
/// Rybka, Ceres, Caissa, Seer, Dragon) are left out.
const ENGINES: [&str; 16] = [
    "stockfish",
    "leela",
    "lc0",
    "lczero",
    "komodo",
    "alphazero",
    "houdini",
    "fritz",
    "shredder",
    "hiarcs",
    "arasan",
    "stoofvlees",
    "ethereal",
    "berserk",
    "koivisto",
    "obsidian",
];

/// Ratings above (the highest FIDE rating ever was 2882) are from online
/// platforms, like chess.com blitz ratings, or of engines.
const MAX_RATING: i32 = 2900;

fn words(s: &str) -> impl Iterator<Item = String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
}

fn fide_ids_since() -> Month {
    Month::from_year_and_month(2024, 3).expect("valid month")
}

/// Reads games of the monthly broadcast dumps. Their tags come from many
/// sources and are inconsistent, so most are parsed leniently: unparsable
/// ratings, titles and time controls are dropped, dates fall back from
/// `UTCDate` to `Date` to the month of the dump, and the speed falls back
/// from `TimeControl` to the clocks of the first moves.
pub struct BroadcastVisitor {
    /// Month of the dump.
    pub month: Option<Month>,
}

#[derive(Default)]
pub struct ParsedBroadcastGame {
    event: Option<String>,
    site: Option<String>,
    date: Option<LaxDate>,
    utc_date: Option<LaxDate>,
    round: Option<String>,
    players: ByColor<Option<String>>,
    elos: ByColor<Option<Rating>>,
    fide_ids: ByColor<Option<FideId>>,
    titles: ByColor<Option<String>>,
    bot: bool,
    result: Option<KnownOutcome>,
    time_control: Option<TimeControlSpeed>,
    variant: Option<Option<Variant>>,
    fen: Option<Fen>,
    broadcast_name: Option<String>,
    url: Option<String>,
    moves: Vec<San>,
    /// Remaining clock after each of the first plies, if given.
    clocks: Vec<Option<u32>>,
}

/// A converted game, and what was changed or derived on the way.
pub struct Converted {
    pub game: LichessGame,
    /// The moves were truncated before an illegal move (common in broadcasts
    /// from electronic boards: the moves before are still good for the
    /// explorer).
    pub truncated: bool,
    /// The speed is from the clocks, without a usable `TimeControl`.
    pub speed_from_clocks: bool,
    /// The speed is from another reading of an ambiguous `TimeControl`, the
    /// one that fits the clocks.
    pub time_control_reread: bool,
    pub dropped_ratings: u64,
    /// Ratings dropped for being higher than any FIDE rating.
    pub implausible_ratings: u64,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn string(value: RawTag<'_>) -> String {
    value.decode_utf8_lossy().into_owned()
}

/// `None` for an unknown tag (`?` or empty).
fn known_tag(value: RawTag<'_>) -> Option<String> {
    Some(string(value)).filter(|tag| !tag.is_empty() && tag != "?")
}

/// Dates like `2026.09.01`, `2026-09-01`, `2026.9.1`, `2026.??.??`.
fn lax_date(value: &[u8]) -> Option<LaxDate> {
    let mut parts = value.split(|&c| matches!(c, b'.' | b'-' | b'/'));
    let year = btoi::btou::<u32>(parts.next()?).ok()?;
    let mut part = || {
        parts
            .next()
            .and_then(|part| btoi::btou::<u8>(part).ok())
            .filter(|&n| n > 0)
    };
    let month = part().filter(|&month| month <= 12);
    let day = month.and(part());
    LaxDate::from_ymd(year, month, day)
        .or_else(|_| LaxDate::from_ymd(year, month, None))
        .ok()
}

fn result(value: &[u8]) -> Option<KnownOutcome> {
    match value {
        b"1/2-1/2" | b"\xc2\xbd-\xc2\xbd" | b"\xc2\xbd - \xc2\xbd" => Some(KnownOutcome::Draw), // ½-½
        _ => Outcome::from_ascii(value).ok().and_then(Outcome::known),
    }
}

/// Variants of broadcasts, `None` for unsupported tags.
fn variant(value: &[u8]) -> Option<Variant> {
    if value.eq_ignore_ascii_case(b"fischerandom") || value.eq_ignore_ascii_case(b"chess960") {
        return Some(Variant::Chess);
    }
    LilaVariant::from_pgn_tag(value)
        .ok()
        .map(LilaVariant::variant)
}

fn rating(value: &[u8]) -> Option<Rating> {
    btoi::btoi::<i32>(value)
        .ok()
        .filter(|&elo| elo > 0)
        .and_then(|elo| Rating::try_from(elo).ok())
}

fn fide_id(value: &[u8]) -> Option<FideId> {
    btoi::btou(value).ok().and_then(FideId::new)
}

fn title(value: RawTag<'_>) -> Option<String> {
    let title = value.decode_utf8_lossy();
    TITLES.contains(&title.as_ref()).then(|| title.into_owned())
}

impl ParsedBroadcastGame {
    fn visit_tag(&mut self, name: &[u8], value: RawTag<'_>) {
        let bytes = value.as_bytes();
        match name {
            b"Event" => self.event = known_tag(value),
            b"Site" => self.site = known_tag(value),
            b"Date" => self.date = lax_date(bytes),
            b"UTCDate" => self.utc_date = lax_date(bytes),
            b"Round" => self.round = known_tag(value),
            b"White" => self.players.white = Some(string(value)),
            b"Black" => self.players.black = Some(string(value)),
            b"WhiteElo" => self.elos.white = rating(bytes),
            b"BlackElo" => self.elos.black = rating(bytes),
            b"WhiteFideId" => self.fide_ids.white = fide_id(bytes),
            b"BlackFideId" => self.fide_ids.black = fide_id(bytes),
            b"WhiteTitle" | b"BlackTitle" if bytes == b"BOT" => self.bot = true,
            b"WhiteTitle" => self.titles.white = title(value),
            b"BlackTitle" => self.titles.black = title(value),
            b"Result" => self.result = result(bytes),
            b"TimeControl" => {
                self.time_control = speed_from_time_control(&value.decode_utf8_lossy())
            }
            b"Variant" => self.variant = Some(variant(bytes)),
            b"FEN" => self.fen = Fen::from_ascii(bytes).ok(),
            b"BroadcastName" => self.broadcast_name = Some(string(value)),
            b"GameURL" => self.url = Some(string(value)),
            _ => {}
        }
    }

    pub fn plies(&self) -> usize {
        self.moves.len()
    }

    /// Whether the game was played by engines: a player with the `BOT`
    /// title, two well-known engines, a player called computer (like
    /// `Computer 1 Mephisto`), or an engine event (TCEC, World Computer
    /// Chess Championships, Leela odds matches).
    pub fn is_engine_game(&self) -> bool {
        let names = self
            .players
            .as_ref()
            .map(|name| name.as_deref().unwrap_or(""));
        let broadcast = self.broadcast_name.as_deref().unwrap_or("");
        self.bot
            || names
                .iter()
                .all(|name| words(name).any(|w| ENGINES.contains(&w.as_str())))
            || names
                .iter()
                .any(|name| words(name).any(|w| w == "computer"))
            || broadcast.contains("TCEC")
            || broadcast.to_lowercase().contains("computer chess")
            || words(broadcast).any(|w| w == "leela")
    }

    pub fn has_result(&self) -> bool {
        self.result.is_some()
    }

    fn context(&self) -> String {
        self.url.as_deref().unwrap_or("?").to_owned()
    }

    /// The date of the game: `UTCDate`, or else `Date`, or else the month of
    /// the dump, but not after the month of the dump.
    fn date(&self, dump_month: Option<Month>) -> Option<LaxDate> {
        let plausible = |date: &LaxDate| dump_month.is_none_or(|m| date.earliest_month() <= m);
        self.utc_date
            .filter(plausible)
            .or(self.date.filter(plausible))
            .or_else(|| {
                dump_month.and_then(|month| {
                    let months = month.months_since_jan_1900();
                    LaxDate::from_ymd(
                        1900 + u32::from(months / 12),
                        Some((months % 12) as u8 + 1),
                        None,
                    )
                    .ok()
                })
            })
    }

    pub fn into_game(self, dump_month: Option<Month>) -> io::Result<Converted> {
        let context = self.context();
        let date = self
            .date(dump_month)
            .ok_or_else(|| invalid(format!("missing date @ {context}")))?;
        let outcome = self
            .result
            .ok_or_else(|| invalid(format!("unknown result @ {context}")))?;
        let url = self
            .url
            .ok_or_else(|| invalid(format!("missing GameURL @ {context}")))?;
        let [white, black] = [self.players.white, self.players.black].map(|name| {
            name.filter(|name| !name.is_empty() && name != "?")
                .ok_or_else(|| invalid(format!("missing player name @ {context}")))
        });
        let (white, black) = (white?, black?);
        let variant = match self.variant {
            None => Variant::Chess,
            Some(Some(variant)) => variant,
            Some(None) => return Err(invalid(format!("unsupported variant @ {context}"))),
        };

        let mut pos = match self.fen {
            None => VariantPosition::new(variant),
            Some(fen) => VariantPosition::from_setup(variant, fen.into(), CastlingMode::Chess960)
                .map_err(|err| invalid(format!("invalid setup: {err} @ {context}")))?,
        };
        let setup = if pos == VariantPosition::new(Variant::Chess) {
            None
        } else {
            Some(pack_setup(&pos))
        };

        let mut encoder = PackedMoves::encoder_with_capacity(self.moves.len());
        let mut truncated = false;
        for (ply, san) in self.moves.iter().enumerate() {
            let m = match san.to_move(&pos) {
                Ok(m) => m,
                Err(err) if ply < 2 => {
                    return Err(invalid(format!("illegal san {san}: {err} @ {context}")));
                }
                Err(_) => {
                    truncated = true;
                    break;
                }
            };
            encoder.encode_next(&pos, m);
            pos.play_unchecked(m);
        }

        let clock_speed = speed_from_clocks(&self.clocks);
        let (speed, speed_from_clocks, time_control_reread) = match (self.time_control, clock_speed)
        {
            (Some(tc), Some(clock_speed)) if tc.alternatives.contains(&clock_speed) => {
                (Some(clock_speed), false, true)
            }
            (Some(tc), _) => (Some(tc.speed), false, false),
            (None, clock_speed) => (clock_speed, clock_speed.is_some(), false),
        };

        let mut elos = self.elos;
        let mut dropped_ratings = 0;
        if dump_month.is_some_and(|month| month >= fide_ids_since()) {
            for (elo, fide_id) in elos.iter_mut().zip(self.fide_ids) {
                if fide_id.is_none() && elo.take().is_some() {
                    dropped_ratings += 1;
                }
            }
        }
        let mut implausible_ratings = 0;
        for elo in elos.iter_mut() {
            if elo.is_some_and(|elo| i32::from(elo) > MAX_RATING) {
                *elo = None;
                implausible_ratings += 1;
            }
        }

        let game = LichessGame {
            players: ByColor {
                white: GamePlayer {
                    title: self.titles.white,
                    name: white,
                    rating: elos.white,
                },
                black: GamePlayer {
                    title: self.titles.black,
                    name: black,
                    rating: elos.black,
                },
            },
            date,
            outcome,
            speed,
            rating_mode: RatingMode::Rated,
            setup,
            event: Some(EventInfo {
                event: self.event,
                site: self.site,
                round: self.round,
                broadcast_name: self.broadcast_name,
                game_url: Some(url),
                fide_ids: self.fide_ids,
            }),
            moves: encoder.finish(),
        };
        Ok(Converted {
            game,
            truncated,
            speed_from_clocks,
            time_control_reread,
            dropped_ratings,
            implausible_ratings,
        })
    }
}

impl Visitor for BroadcastVisitor {
    type Tags = ParsedBroadcastGame;
    type Movetext = ParsedBroadcastGame;
    type Output = ParsedBroadcastGame;

    fn begin_tags(&mut self) -> ControlFlow<Self::Output, Self::Tags> {
        ControlFlow::Continue(ParsedBroadcastGame::default())
    }

    fn tag(
        &mut self,
        tags: &mut Self::Tags,
        name: &[u8],
        value: RawTag<'_>,
    ) -> ControlFlow<Self::Output> {
        tags.visit_tag(name, value);
        ControlFlow::Continue(())
    }

    fn begin_movetext(&mut self, tags: Self::Tags) -> ControlFlow<Self::Output, Self::Movetext> {
        ControlFlow::Continue(tags)
    }

    fn begin_variation(
        &mut self,
        _movetext: &mut Self::Movetext,
    ) -> ControlFlow<Self::Output, Skip> {
        ControlFlow::Continue(Skip(true))
    }

    fn san(
        &mut self,
        movetext: &mut Self::Movetext,
        san_plus: SanPlus,
    ) -> ControlFlow<Self::Output> {
        movetext.moves.push(san_plus.san);
        ControlFlow::Continue(())
    }

    fn comment(
        &mut self,
        movetext: &mut Self::Movetext,
        comment: RawComment<'_>,
    ) -> ControlFlow<Self::Output> {
        let ply = movetext.moves.len();
        if (1..=CLOCK_PLIES).contains(&ply)
            && let Some(clock) = clock(comment.as_bytes())
        {
            movetext.clocks.resize(ply, None);
            movetext.clocks[ply - 1] = Some(clock);
        }
        ControlFlow::Continue(())
    }

    fn end_game(&mut self, movetext: Self::Movetext) -> Self::Output {
        movetext
    }
}

#[cfg(test)]
mod tests {
    use pgn_reader::Reader;

    use super::*;
    use crate::packed::Speed;

    fn read(pgn: &str) -> io::Result<LichessGame> {
        let month = Month::from_year_and_month(2026, 9).ok();
        let mut reader = Reader::new(pgn.as_bytes());
        reader
            .read_game(&mut BroadcastVisitor { month })
            .unwrap()
            .unwrap()
            .into_game(month)
            .map(|converted| converted.game)
    }

    #[test]
    fn test_lax_date() {
        let ymd = |y, m, d| LaxDate::from_ymd(y, m, d).ok();
        assert_eq!(lax_date(b"2026.09.01"), ymd(2026, Some(9), Some(1)));
        assert_eq!(lax_date(b"2026-09-01"), ymd(2026, Some(9), Some(1)));
        assert_eq!(lax_date(b"2026.9.1"), ymd(2026, Some(9), Some(1)));
        assert_eq!(lax_date(b"2026.??.??"), ymd(2026, None, None));
        assert_eq!(lax_date(b"2026.02.32"), ymd(2026, Some(2), None));
        assert_eq!(lax_date(b"????.??.??"), None);
        assert_eq!(lax_date(b"NaN-NaN-NaN"), None);
        assert_eq!(lax_date(b"1850.01.01"), None);
    }

    #[test]
    fn test_broadcast_game() {
        let game = read(
            r#"[Event "National Rapid Chess Championship 2026"]
[Site "idChess.com"]
[Date "2026.09.01"]
[Round "1"]
[White "A"]
[Black "B"]
[Result "½-½"]
[WhiteElo "2501"]
[BlackElo "0"]
[WhiteTitle "GM"]
[BlackTitle "k"]
[TimeControl "15+10"]
[Variant "Standard"]
[BroadcastName "Malaysia National Rapid Chess Championship 2026"]
[GameURL "https://lichess.org/broadcast/m/round-1/vj6q1Jy4/Oj3KMgA1"]

1. e4 { [%clk 0:15:09] } 1... e5 2. Nf3 1/2-1/2
"#,
        )
        .unwrap();
        assert_eq!(game.outcome, KnownOutcome::Draw);
        assert_eq!(game.speed, Some(Speed::Rapid));
        assert_eq!(game.players.white.title.as_deref(), Some("GM"));
        assert_eq!(game.players.black.title, None);
        assert_eq!(game.players.black.rating, None);
        assert_eq!(
            game.date,
            LaxDate::from_ymd(2026, Some(9), Some(1)).unwrap()
        );
        let event = game.event.unwrap();
        assert_eq!(event.round.as_deref(), Some("1"));
        assert_eq!(
            event.broadcast_name.as_deref(),
            Some("Malaysia National Rapid Chess Championship 2026")
        );
        assert_eq!(
            event.game_url.as_deref(),
            Some("https://lichess.org/broadcast/m/round-1/vj6q1Jy4/Oj3KMgA1")
        );
    }

    #[test]
    fn test_unknown_event_tags() {
        let event = read(
            "[Event \"?\"]\n[Site \"\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n\n1. e4 e5 1-0\n",
        )
        .unwrap()
        .event
        .unwrap();
        assert_eq!((event.event, event.site, event.round), (None, None, None));
    }

    #[test]
    fn test_date_fallback() {
        let game = |tags: &str| {
            read(&format!(
                "{tags}[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n\n1. e4 e5 1-0\n"
            ))
            .unwrap()
            .date
        };
        let ymd = |y, m, d| LaxDate::from_ymd(y, m, d).unwrap();
        assert_eq!(
            game("[Date \"2026.08.31\"]\n[UTCDate \"2026.09.01\"]\n"),
            ymd(2026, Some(9), Some(1))
        );
        assert_eq!(
            game("[Date \"2026.08.31\"]\n"),
            ymd(2026, Some(8), Some(31))
        );
        // Dates after the dump are implausible.
        assert_eq!(
            game("[Date \"2026.08.30\"]\n[UTCDate \"2027.01.01\"]\n"),
            ymd(2026, Some(8), Some(30))
        );
        assert_eq!(game("[Date \"????.??.??\"]\n"), ymd(2026, Some(9), None));
    }

    #[test]
    fn test_skipped() {
        let err = |pgn: &str| read(pgn).unwrap_err().to_string();
        assert!(
            err("[White \"A\"]\n[Black \"B\"]\n[Result \"*\"]\n[GameURL \"u\"]\n\n1. e4 *\n")
                .contains("unknown result")
        );
        assert!(
            err("[White \"A\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n\n1. e4 1-0\n")
                .contains("missing player")
        );
        assert!(err("[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[Variant \"Bughouse\"]\n[GameURL \"u\"]\n\n1. e4 1-0\n").contains("unsupported variant"));
    }

    #[test]
    fn test_truncated() {
        let mut reader = Reader::new(
            &b"[Date \"2026.01.01\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n\n1. e4 e5 2. Ke3 1-0\n"[..],
        );
        let Converted {
            game, truncated, ..
        } = reader
            .read_game(&mut BroadcastVisitor { month: None })
            .unwrap()
            .unwrap()
            .into_game(None)
            .unwrap();
        assert!(truncated);
        let mut pos = game.initial_position().unwrap();
        let mut decoder = game.moves.decode().unwrap();
        let mut plies = 0;
        while let Some(m) = decoder.decode_next(&pos).unwrap() {
            pos.play_unchecked(m);
            plies += 1;
        }
        assert_eq!(plies, 2);
    }

    #[test]
    fn test_engine_game() {
        let engine = |tags: &str| {
            Reader::new(format!("{tags}[Result \"1-0\"]\n\n1. e4 e5 1-0\n").as_bytes())
                .read_game(&mut BroadcastVisitor { month: None })
                .unwrap()
                .unwrap()
                .is_engine_game()
        };
        assert!(engine("[WhiteTitle \"BOT\"]\n"));
        assert!(!engine("[WhiteTitle \"GM\"]\n"));
        assert!(engine(
            "[White \"Stockfish 14\"]\n[Black \"LCZero 0.33-dev\"]\n"
        ));
        assert!(!engine(
            "[White \"Stockfish 14\"]\n[Black \"Carlsen, Magnus\"]\n"
        ));
        assert!(!engine(
            "[White \"Rybka, Simon\"]\n[Black \"Ceres, Dragos\"]\n"
        ));
        assert!(engine(
            "[White \"Timman, Jan\"]\n[Black \"Computer 1 Mephisto\"]\n"
        ));
        assert!(engine("[BroadcastName \"TCEC Season 21 Superfinal\"]\n"));
        assert!(engine(
            "[BroadcastName \"World Computer Chess Championships\"]\n"
        ));
        assert!(engine(
            "[BroadcastName \"Leela vs GM David Navara: Knight Odds Match\"]\n"
        ));
        assert!(!engine(
            "[BroadcastName \"CCC & NACCL FRC World Championship Qualifier\"]\n"
        ));
    }

    #[test]
    fn test_speed_from_clocks() {
        let game = |time_control: &str| {
            read(&format!(
                "[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n{time_control}\n1. e4 {{ [%clk 0:03:01] }} 1... e5 {{ [%clk 0:03:00] }} 2. Nf3 {{ [%clk 0:03:02] }} 1-0\n"
            ))
            .unwrap()
            .speed
        };
        assert_eq!(game(""), Some(Speed::Blitz));
        assert_eq!(game("[TimeControl \"-\"]\n"), Some(Speed::Blitz));
        assert_eq!(game("[TimeControl \"90+30\"]\n"), Some(Speed::Classical));
        // Read as 3 minutes rather than 180 minutes, to fit the clocks.
        assert_eq!(game("[TimeControl \"180\"]\n"), Some(Speed::Blitz));
        assert_eq!(game("[TimeControl \"3\"]\n"), Some(Speed::Blitz));
    }

    #[test]
    fn test_ratings_without_fide_id() {
        let ratings = |month| {
            let mut reader = Reader::new(
                &b"[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n[WhiteElo \"2400\"]\n[WhiteFideId \"1503014\"]\n[BlackElo \"1200\"]\n[BlackFideId \"0\"]\n\n1. e4 e5 1-0\n"[..],
            );
            let month = Month::from_year_and_month(2024, month).ok();
            let converted = reader
                .read_game(&mut BroadcastVisitor { month })
                .unwrap()
                .unwrap()
                .into_game(month)
                .unwrap();
            let players = converted.game.players;
            assert_eq!(
                converted.game.event.unwrap().fide_ids,
                ByColor {
                    white: FideId::new(1503014),
                    black: None,
                }
            );
            (
                players.white.rating.map(i32::from),
                players.black.rating.map(i32::from),
                converted.dropped_ratings,
            )
        };
        assert_eq!(ratings(2), (Some(2400), Some(1200), 0));
        assert_eq!(ratings(3), (Some(2400), None, 1));
    }

    #[test]
    fn test_implausible_rating() {
        let game = read(
            "[White \"Carlsen, Magnus\"]\n[Black \"Nakamura, Hikaru\"]\n[Result \"1-0\"]\n[GameURL \"u\"]\n[WhiteElo \"3318\"]\n[WhiteFideId \"1503014\"]\n[BlackElo \"2882\"]\n[BlackFideId \"2016192\"]\n\n1. e4 e5 1-0\n",
        )
        .unwrap();
        assert_eq!(game.players.white.rating, None);
        assert_eq!(game.players.black.rating.map(i32::from), Some(2882));
    }

    #[test]
    fn test_chess960() {
        let game = read(
            "[White \"A\"]\n[Black \"B\"]\n[Result \"0-1\"]\n[Variant \"Fischerandom\"]\n[FEN \"bbqnnrkr/pppppppp/8/8/8/8/PPPPPPPP/BBQNNRKR w KQkq - 0 1\"]\n[GameURL \"u\"]\n\n1. e4 e5 0-1\n",
        )
        .unwrap();
        assert!(game.setup.is_some());
        assert_eq!(game.initial_position().unwrap().variant(), Variant::Chess);
    }
}
