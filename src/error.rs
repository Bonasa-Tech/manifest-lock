use pinocchio::error::ProgramError;

/// Custom errors, returned as `ProgramError::Custom(code)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum LockError {
    InvalidSpread = 0,
    InvalidLevelCount = 1,
    InvalidLevel = 2,
    CrossedLadder = 3,
    InvalidStatus = 4,
    InvalidWriteRange = 5,
    NotCreator = 6,
    InvalidMarket = 7,
    InvalidMint = 8,
    InvalidTokenAccount = 9,
    Underfunded = 10,
    InvalidCount = 11,
    InvalidLockAccount = 12,
    InvalidVault = 13,
    NumericalOverflow = 14,
    /// A Token-2022 extension that would break the lock or the market.
    MintExtensionNotAllowed = 15,
    /// `Sweep` found no excess bids and no idle quote.
    NothingToSweep = 16,
    /// `Sweep` was given a payout account that isn't the creator's or the
    /// fee wallet's quote account.
    InvalidRecipient = 17,
    /// Only the lock's creator or `FEE_WALLET` may send `Sweep`.
    NotSweeper = 18,
    /// `Sweep` refuses while the base mint can still mint: future supply
    /// could sell into the floor, so no bid is provably surplus.
    MintAuthorityLive = 19,
    /// `PlaceLevels` was given trailing accounts that aren't one group of
    /// Manifest global accounts per side of the market.
    InvalidGlobalAccounts = 20,
    /// Wrapped SOL can't be a lock's base mint: its mint reports no supply,
    /// so `Sweep` could not tell which floor bids holders can still reach.
    NativeBaseMint = 21,
}

impl From<LockError> for ProgramError {
    fn from(e: LockError) -> Self {
        ProgramError::Custom(e as u32)
    }
}
