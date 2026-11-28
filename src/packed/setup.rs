use shakmaty::{
    ByColor, CastlingMode, EnPassantMode, Position, PositionError, RemainingChecks, Setup,
    packed::PackedSetup,
    variant::{Variant, VariantPosition},
};
use thiserror::Error;

pub fn pack_setup(pos: &VariantPosition) -> PackedSetup {
    let mut setup = pos.to_setup(EnPassantMode::Legal);
    convert_three_check(&mut setup, pos.variant());
    PackedSetup::pack_variant_normalized(&setup, pos.variant())
        .expect("setup of valid position is packable")
}

#[derive(Error, Debug)]
#[error("setup no longer considered valid: {0}")]
pub struct InvalidSetup(Box<PositionError<VariantPosition>>);

pub fn unpack_setup(bytes: Option<&[u8]>) -> Result<VariantPosition, InvalidSetup> {
    let Some(bytes) = bytes else {
        return Ok(VariantPosition::new(Variant::Chess));
    };
    let (mut setup, variant) = PackedSetup::try_from_bytes(bytes)
        .expect("setup within size limit")
        .unpack_variant()
        .expect("unpackable setup");
    convert_three_check(&mut setup, variant);
    VariantPosition::from_setup(variant, setup, CastlingMode::Chess960)
        .map_err(|err| InvalidSetup(Box::new(err)))
}

/// Converts remaining checks to/from the format of shakmaty 0.30.x.
fn convert_three_check(setup: &mut Setup, variant: Variant) {
    if variant == Variant::ThreeCheck {
        let checks: ByColor<RemainingChecks> = setup.remaining_checks.unwrap_or_default();
        setup.remaining_checks = Some(
            checks
                .into_swapped()
                .map(|remaining| RemainingChecks::new(3 - u32::from(remaining))),
        );
    }
}

#[cfg(test)]
mod tests {
    use shakmaty::fen::Fen;

    use super::*;

    #[test]
    fn test_three_check_disk_format() {
        for (fen, hex) in [
            (
                "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 3+3 0 1",
                "ffff00000000ffff2d844ad200000000111111113e955be300000533",
            ),
            (
                "rnbqkbnr/pppp1ppp/8/4p3/3P4/8/PPP1PPPP/RNBQKBNR w KQkq - 2+1 0 2",
                "ffef00100800f7ff2d844ad200000000111111113e955be300000512",
            ),
        ] {
            let pos = VariantPosition::from_setup(
                Variant::ThreeCheck,
                fen.parse::<Fen>().expect("valid fen").into_setup(),
                CastlingMode::Chess960,
            )
            .expect("legal position");
            let packed = pack_setup(&pos);
            let actual: String = packed
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(actual, hex, "{fen}");
            let unpacked = unpack_setup(Some(packed.as_bytes())).expect("valid position");
            assert_eq!(unpacked.variant(), Variant::ThreeCheck);
            assert_eq!(unpacked.board(), pos.board(), "{fen}");
            assert_eq!(unpacked.remaining_checks(), pos.remaining_checks(), "{fen}");
        }
    }
}
