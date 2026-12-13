use crate::packed::Speed;

/// Seconds for a number with an optional unit, starting at `rest`: minutes
/// for `m`, `min`, `'`, seconds for `s`, `sec`, `seg`, `"`, hours for `h`.
/// Without a unit, small numbers are minutes (`90+30`) and large numbers
/// seconds (`5400+30`, `600`).
fn seconds(n: u32, rest: &str, default_minutes: bool) -> u32 {
    let rest = rest.trim_start();
    if is_seconds(rest) {
        return n;
    }
    match rest.chars().next() {
        Some('m' | 'M' | '\'' | '’') => n.saturating_mul(60),
        Some('s' | 'S' | '"' | '”') => n,
        Some('h' | 'H') => n.saturating_mul(3600),
        _ if default_minutes && n <= 150 => n.saturating_mul(60),
        _ => n,
    }
}

/// Whether the text after a number is a unit of seconds (`s`, `"`, `''`).
fn is_seconds(rest: &str) -> bool {
    let rest = rest.trim_start();
    rest.starts_with(['s', 'S', '"', '”']) || rest.starts_with("''") || rest.starts_with("’’")
}

/// Numbers of the string, with the text that follows each.
fn numbers(s: &str) -> impl Iterator<Item = (u32, &str)> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let start = rest.find(|c: char| c.is_ascii_digit())?;
        let digits = &rest[start..];
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        let n = digits[..end].parse().unwrap_or(u32::MAX);
        rest = &digits[end..];
        Some((n, rest))
    })
}

/// The speed of a `TimeControl` tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeControlSpeed {
    pub speed: Speed,
    /// Speeds of other readings, where the tag is ambiguous: a base time
    /// without unit in the other unit (`60+1` as 60 seconds rather than 60
    /// minutes), or colons as in `h:mm:ss` rather than between periods
    /// (`1:30:00+30`). Only speeds that occur over the board.
    pub alternatives: Vec<Speed>,
}

impl TimeControlSpeed {
    fn new(base: u32, increment: u32, alternatives: &[(u32, u32)]) -> TimeControlSpeed {
        let speed = Speed::from_seconds_and_increment(base, increment);
        let mut speeds = Vec::new();
        for &(base, increment) in alternatives {
            let alternative = Speed::from_seconds_and_increment(base, increment);
            if alternative != speed
                && !speeds.contains(&alternative)
                && !matches!(alternative, Speed::UltraBullet | Speed::Correspondence)
            {
                speeds.push(alternative);
            }
        }
        TimeControlSpeed {
            speed,
            alternatives: speeds,
        }
    }
}

/// The reading of a base time `n` without unit in the other unit, given
/// that it was taken as `seconds`. As seconds only if a whole number of
/// minutes with an increment of at most a tenth of it (`60+1`, not `90+30`).
fn other_unit(n: u32, seconds: u32, increment: u32) -> Option<(u32, u32)> {
    if seconds == n {
        Some((n.saturating_mul(60), increment))
    } else {
        (n.is_multiple_of(60) && increment.saturating_mul(10) <= n).then_some((n, increment))
    }
}

/// Readings of `h:mm:ss`, `h:mm` or `m:ss` (optionally `+increment`).
fn colon_readings(tag: &str) -> Vec<(u32, u32)> {
    let (time, increment) = tag.split_once('+').unwrap_or((tag, "0"));
    let Ok(increment) = increment.parse::<u32>() else {
        return Vec::new();
    };
    let parts: Option<Vec<u32>> = time.split(':').map(|part| part.parse().ok()).collect();
    match parts.as_deref() {
        Some(&[h, m, s]) if m < 60 && s < 60 => vec![(h * 3600 + m * 60 + s, increment)],
        Some(&[a, b]) if b < 60 => vec![(a * 3600 + b * 60, increment), (a * 60 + b, increment)],
        _ => Vec::new(),
    }
}

/// Classifies the free form `TimeControl` tags of broadcasts, like
/// `5400+30`, `90+30` (minutes and seconds), `40/5400+30:1800+30`,
/// `90 min/40 moves + 30 min + 30 sec/move`, `G: 3 min + 2 seconds per
/// move`, like lichess: the base time of the first period plus 40 times the
/// increment. `None` if there are no numbers.
pub fn speed_from_time_control(tag: &str) -> Option<TimeControlSpeed> {
    let tag = tag.trim().trim_end_matches('"');
    let compact = !tag.is_empty()
        && tag
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '/' | ':'));
    if compact {
        // PGN style: periods separated by colons, moves/seconds+increment.
        let first = tag.split(':').next().expect("first period");
        let first = first.rsplit('/').next().expect("time");
        let (base, increment) = first.split_once('+').unwrap_or((first, "0"));
        let n: u32 = base.parse().ok()?;
        let base = seconds(n, "", true);
        let increment = increment.parse::<u32>().ok().unwrap_or(0);
        let mut alternatives: Vec<_> = other_unit(n, base, increment).into_iter().collect();
        alternatives.extend(colon_readings(tag));
        return Some(TimeControlSpeed::new(base, increment, &alternatives));
    }

    let mut tokens = numbers(tag).peekable();
    let mut numbers_after_base;
    // Skip a count of periods (2x90min) or of moves (40/90).
    let (n, rest, base) = loop {
        let (n, rest) = tokens.next()?;
        if !rest.trim_start().starts_with(['x', 'X', '/']) || tokens.peek().is_none() {
            numbers_after_base = tokens;
            break (n, rest, seconds(n, rest, true));
        }
    };
    let next_number = numbers_after_base.peek().map(|&(m, _)| m);
    // The increment is the first number in seconds, or else the bare
    // number right after the first plus (90+30, 90 + 30).
    let increment = numbers_after_base
        .find(|(_, rest)| is_seconds(rest))
        .or_else(|| {
            let (_, after_plus) = tag.split_once('+')?;
            numbers(after_plus).next().filter(|(_, rest)| {
                is_seconds(rest)
                    || !rest
                        .trim_start()
                        .starts_with(['m', 'M', 'h', 'H', '\'', '’'])
            })
        })
        .map_or(0, |(n, _)| n);
    let mut alternatives = Vec::new();
    let after = rest.trim_start();
    if !after.starts_with(['m', 'M', '\'', '’', 's', 'S', '"', '”', 'h', 'H']) {
        alternatives.extend(other_unit(n, base, increment));
    }
    // Hours and minutes (1:30:00 +30, 1.30 + 30).
    if after.starts_with([':', '.'])
        && let Some(m) = next_number
        && m < 60
    {
        alternatives.push((n.saturating_mul(3600) + m * 60, increment));
    }
    Some(TimeControlSpeed::new(base, increment, &alternatives))
}

/// Clocks of this many plies are used to estimate the time control.
pub const CLOCK_PLIES: usize = 30;

/// Seconds of a `[%clk h:mm:ss]` command in a comment, ignoring fractions.
pub fn clock(comment: &[u8]) -> Option<u32> {
    let start = comment.windows(5).position(|w| w == b"[%clk")? + 5;
    let value = comment[start..].trim_ascii_start();
    let end = value
        .iter()
        .position(|&c| !matches!(c, b'0'..=b'9' | b':'))?;
    let mut seconds: u32 = 0;
    for part in value[..end].split(|&c| c == b':') {
        seconds = seconds
            .checked_mul(60)?
            .checked_add(btoi::btou(part).ok()?)?;
    }
    Some(seconds)
}

/// Estimates the speed from the remaining clock after each of the first
/// plies: the increment is the largest gain of a player's clock between two
/// of their moves (moves played in under a second gain about the
/// increment), and the base time is the largest clock of the first two
/// moves of each player, minus the increment it may include. `None` for
/// speeds that do not occur over the board, which are mostly clocks that were
/// not running (`0:00:00`).
pub fn speed_from_clocks(clocks: &[Option<u32>]) -> Option<Speed> {
    let initial = clocks.iter().take(4).flatten().max()?;
    let increment = clocks
        .iter()
        .zip(clocks.iter().skip(2))
        .filter_map(|(&before, &after)| after?.checked_sub(before?))
        .filter(|&gain| gain <= MAX_INCREMENT)
        .max()
        .unwrap_or(0);
    Some(Speed::from_seconds_and_increment(
        initial.saturating_sub(increment),
        increment,
    ))
    .filter(|speed| !matches!(speed, Speed::UltraBullet | Speed::Correspondence))
}

/// Larger gains are corrections or added time, not increments.
const MAX_INCREMENT: u32 = 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_time_control_alternatives() {
        let alternatives = |tag| speed_from_time_control(tag).unwrap().alternatives;
        assert_eq!(alternatives("60+1"), vec![Speed::Bullet]);
        assert_eq!(alternatives("1:30:00+30"), vec![Speed::Classical]);
        assert_eq!(alternatives("90 min + 30 s"), vec![]);
        assert_eq!(alternatives("40/5400+30:1800+30"), vec![]);
        assert_eq!(alternatives("5400+30"), vec![]);
        assert_eq!(alternatives("90+30"), vec![]);
        assert_eq!(alternatives("3+2"), vec![]);
        assert_eq!(alternatives("1:30:00 +30"), vec![Speed::Classical]);
        assert_eq!(
            alternatives("1.30 + 30 sec increment"),
            vec![Speed::Classical]
        );
    }

    #[test]
    fn test_clock() {
        assert_eq!(clock(b"[%clk 1:30:59]"), Some(5459));
        assert_eq!(clock(b" [%eval 0.17] [%clk 0:03:02.5] "), Some(182));
        assert_eq!(clock(b"[%clk 2:59]"), Some(179));
        assert_eq!(clock(b"[%emt 0:00:05]"), None);
        assert_eq!(clock(b"[%clk ]"), None);
    }

    #[test]
    fn test_speed_from_clocks() {
        let classical = [5428, 5427, 5449, 5452, 5470, 5480].map(Some);
        assert_eq!(speed_from_clocks(&classical), Some(Speed::Classical));
        let blitz = [Some(181), Some(180), Some(179), None, Some(177), Some(178)];
        assert_eq!(speed_from_clocks(&blitz), Some(Speed::Blitz));
        // 15+10, with a correction by the arbiter.
        let rapid = [905, 903, 908, 907, 1500, 910].map(Some);
        assert_eq!(speed_from_clocks(&rapid), Some(Speed::Rapid));
        assert_eq!(speed_from_clocks(&[None, None]), None);
        assert_eq!(speed_from_clocks(&[Some(0), Some(0), Some(0)]), None);
        assert_eq!(speed_from_clocks(&[]), None);
    }

    #[test]
    fn test_speed_from_time_control() {
        for (tag, speed) in [
            ("90+30", Some(Speed::Classical)),
            ("5400+30", Some(Speed::Classical)),
            ("3+2", Some(Speed::Blitz)),
            ("180+2", Some(Speed::Blitz)),
            ("15+10", Some(Speed::Rapid)),
            ("600", Some(Speed::Rapid)),
            ("600+2", Some(Speed::Rapid)),
            ("12+3", Some(Speed::Rapid)),
            ("1+0", Some(Speed::Bullet)),
            ("40/5400+30:1800+30", Some(Speed::Classical)),
            ("40/5400+30:1800+30\"", Some(Speed::Classical)),
            (
                "90 minutes with 30 seconds increment from move 1",
                Some(Speed::Classical),
            ),
            ("90min./40 + 30min. + 30s./move", Some(Speed::Classical)),
            ("2x90min/40moves+30min+30s/move", Some(Speed::Classical)),
            ("G: 3 min + 2 seconds per move", Some(Speed::Blitz)),
            ("G: 15 min + 10 seconds added per move", Some(Speed::Rapid)),
            ("3 min + 2 seg", Some(Speed::Blitz)),
            ("3 mins + 2 seconds increment", Some(Speed::Blitz)),
            ("10'+5\"", Some(Speed::Rapid)),
            ("7'+3''", Some(Speed::Rapid)),
            ("90 30", Some(Speed::Classical)),
            ("25+10", Some(Speed::Classical)),
            ("-", None),
            ("?", None),
            ("", None),
        ] {
            assert_eq!(
                speed_from_time_control(tag).map(|tc| tc.speed),
                speed,
                "{tag}"
            );
        }
    }
}
