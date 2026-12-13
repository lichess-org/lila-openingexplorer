use std::num::NonZeroU32;

use arbitrary::Arbitrary;
use serde::Serialize;

#[derive(Arbitrary, Serialize, Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct FideId(NonZeroU32);

impl FideId {
    pub fn new(id: u32) -> Option<FideId> {
        NonZeroU32::new(id).map(FideId)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }
}
