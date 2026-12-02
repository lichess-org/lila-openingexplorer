use crate::packed::Speed;

/// Seconds for a number with an optional unit, starting at `rest`: minutes
/// for `m`, `min`, `'`, seconds for `s`, `sec`, `seg`, `"`, hours for `h`.
/// Without a unit, small numbers are minutes (`90+30`) and large numbers
/// seconds (`5400+30`, `600`).
fn seconds(n: u32, rest: &str, default_minutes: bool) -> u32 {
    let rest = rest.trim_start();
    match rest.chars().next() {
        Some('m' | 'M' | '\'' | '’') => n.saturating_mul(60),
        Some('s' | 'S' | '"' | '”') => n,
        Some('h' | 'H') => n.saturating_mul(3600),
        _ if default_minutes && n <= 150 => n.saturating_mul(60),
        _ => n,
    }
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

/// Classifies the free form `TimeControl` tags of broadcasts, like
/// `5400+30`, `90+30` (minutes and seconds), `40/5400+30:1800+30`,
/// `90 min/40 moves + 30 min + 30 sec/move`, `G: 3 min + 2 seconds per
/// move`, like lichess: the base time of the first period plus 40 times the
/// increment. `None` if there are no numbers.
pub fn speed_from_time_control(tag: &str) -> Option<Speed> {
    let tag = tag.trim().trim_end_matches('"');
    let compact = !tag.is_empty()
        && tag
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '/' | ':'));
    let (base, increment) = if compact {
        // PGN style: periods separated by colons, moves/seconds+increment.
        let first = tag.split(':').next().expect("first period");
        let first = first.rsplit('/').next().expect("time");
        let (base, increment) = first.split_once('+').unwrap_or((first, "0"));
        let base: u32 = base.parse().ok()?;
        (
            seconds(base, "", true),
            increment.parse::<u32>().ok().unwrap_or(0),
        )
    } else {
        let mut tokens = numbers(tag).peekable();
        let mut numbers_after_base;
        // Skip a count of periods (2x90min) or of moves (40/90).
        let base = loop {
            let (n, rest) = tokens.next()?;
            if !rest.trim_start().starts_with(['x', 'X', '/']) || tokens.peek().is_none() {
                numbers_after_base = tokens;
                break seconds(n, rest, true);
            }
        };
        // The increment is the first number in seconds, or else the bare
        // number right after the first plus (90+30, 90 + 30).
        let increment = numbers_after_base
            .find(|(_, rest)| rest.trim_start().starts_with(['s', 'S', '"', '”']))
            .or_else(|| {
                let (_, after_plus) = tag.split_once('+')?;
                numbers(after_plus).next().filter(|(_, rest)| {
                    !rest
                        .trim_start()
                        .starts_with(['m', 'M', 'h', 'H', '\'', '’'])
                })
            })
            .map_or(0, |(n, _)| n);
        (base, increment)
    };
    Some(Speed::from_seconds_and_increment(base, increment))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ("90 30", Some(Speed::Classical)),
            ("25+10", Some(Speed::Classical)),
            ("-", None),
            ("?", None),
            ("", None),
        ] {
            assert_eq!(speed_from_time_control(tag), speed, "{tag}");
        }
    }
}
